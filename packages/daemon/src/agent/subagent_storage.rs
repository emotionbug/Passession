use super::super::storage;
use super::{SubagentStore, Timeline, limit_item_content};
use anyhow::{Context, Result, anyhow, bail, ensure};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(unix)]
use std::fs::File;
use std::{
    fmt, fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy)]
pub(crate) enum SubagentReplay<'a> {
    Parent,
    Child { id: &'a str, authoritative: bool },
}
impl SubagentReplay<'_> {
    fn skips(self, error: &SubagentStorageUnavailable) -> bool {
        match self {
            Self::Parent => true,
            Self::Child { id, .. } => error.child.as_deref().is_some_and(|child| child != id),
        }
    }
}

pub struct SubagentDeletionResult {
    pub deleted: Vec<String>,
    pub skipped: Vec<(String, String)>,
}

/// Child timelines kept hydrated after an operation. Each holds one WAL
/// connection (database, `-wal` and `-shm` descriptors).
const RESIDENT_CHILDREN: usize = 16;
/// Stored JSON bytes of all hydrated children kept after an operation. A child
/// larger than this is hydrated only for the write or replay that needs it.
const RESIDENT_BYTES: u64 = 32 << 20;
/// Open parent catalog connections. Descriptor indexes stay resident without one.
const OPEN_CATALOGS: usize = 8;
const INSERT_CHILD: &str =
    "INSERT INTO children(id) VALUES (?1) ON CONFLICT(id) DO UPDATE SET empty_epoch=NULL";
const UPSERT_CHILD: &str = "INSERT INTO children(id, descriptor, empty_epoch) VALUES (?1, ?2, ?3) \
    ON CONFLICT(id) DO UPDATE SET descriptor=excluded.descriptor";

/// Persisted subagent state that cannot be read or written without replacing or
/// discarding stored bytes. Scoped to one parent catalog (`child: None`) or one
/// child; the files are left exactly as found.
#[derive(Clone, Debug)]
pub struct SubagentStorageUnavailable {
    pub parent: String,
    pub child: Option<String>,
    pub reason: String,
}
impl fmt::Display for SubagentStorageUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.child {
            Some(child) => write!(
                formatter,
                "Subagent '{child}' of agent '{}' is unavailable: {}",
                self.parent, self.reason
            ),
            None => write!(
                formatter,
                "Subagents of agent '{}' are unavailable: {}",
                self.parent, self.reason
            ),
        }
    }
}
impl std::error::Error for SubagentStorageUnavailable {}
impl SubagentStorageUnavailable {
    fn new(parent: &str, child: Option<&str>, reason: String) -> Self {
        Self {
            parent: parent.to_owned(),
            child: child.map(str::to_owned),
            reason,
        }
    }
}
fn unavailable(parent: &str, child: Option<&str>, reason: String) -> anyhow::Error {
    anyhow::Error::new(SubagentStorageUnavailable::new(parent, child, reason))
}

enum ChildStorage {
    Empty(String),
    Stored,
    Unavailable(String),
}

/// Index of one parent's catalog. Children are hydrated separately.
pub(super) struct Catalog {
    children: HashMap<String, ChildStorage>,
    /// Children the user deleted. Replayed history and provider events for
    /// them are dropped so a deletion survives restarts and agent resumes;
    /// only a live `running` upsert (the child runs again) lifts it.
    tombstones: HashSet<String>,
    connection: Option<Connection>,
    used: u64,
}

struct Resident {
    used: u64,
    /// Stored JSON bytes; appends add their row size (an upper bound when an
    /// append merges into an existing row) until the next reload re-measures.
    bytes: u64,
}

/// Hydrated cataloged children. Memory-only parents are never tracked here.
pub(super) struct Residency {
    clock: u64,
    children: HashMap<(String, String), Resident>,
    bytes: u64,
    max_children: usize,
    max_bytes: u64,
    max_catalogs: usize,
}
impl Default for Residency {
    fn default() -> Self {
        Self {
            clock: 0,
            children: HashMap::new(),
            bytes: 0,
            max_children: RESIDENT_CHILDREN,
            max_bytes: RESIDENT_BYTES,
            max_catalogs: OPEN_CATALOGS,
        }
    }
}
impl Residency {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
    fn admit(&mut self, key: (String, String), bytes: u64) {
        let used = self.tick();
        if let Some(previous) = self.children.insert(key, Resident { used, bytes }) {
            self.bytes -= previous.bytes;
        }
        self.bytes += bytes;
    }
    fn touch(&mut self, key: &(String, String)) {
        let used = self.tick();
        if let Some(resident) = self.children.get_mut(key) {
            resident.used = used;
        }
    }
    fn grow(&mut self, key: &(String, String), bytes: u64) {
        if let Some(resident) = self.children.get_mut(key) {
            resident.bytes += bytes;
            self.bytes += bytes;
        }
    }
    fn evict(&mut self, key: &(String, String)) {
        if let Some(resident) = self.children.remove(key) {
            self.bytes -= resident.bytes;
        }
    }
    fn exceeded(&self) -> bool {
        self.children.len() > self.max_children || self.bytes > self.max_bytes
    }
    pub(super) fn forget_parent(&mut self, parent: &str) {
        let keys: Vec<_> = self
            .children
            .keys()
            .filter(|(owner, _)| owner == parent)
            .cloned()
            .collect();
        for key in keys {
            self.evict(&key);
        }
    }
}

fn timeline_path(root: &Path, parent: &str, id: &str) -> PathBuf {
    root.join(parent).join(format!(
        "{}.sqlite3",
        hex::encode(Sha256::digest(id.as_bytes()))
    ))
}
fn identity(parent: &str, id: &str) -> String {
    serde_json::to_string(&[parent, id]).expect("string identity")
}
fn open_catalog(path: &Path, parent: &str) -> Result<Connection> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let (version, stored): (i64, String) =
        connection.query_row("SELECT version, parent_id FROM identity", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    ensure!(
        version == 1 && stored == parent,
        "Subagent catalog identity mismatch"
    );
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    // Additive: catalogs written before deletions existed gain it on open.
    connection.execute_batch("CREATE TABLE IF NOT EXISTS tombstones(id TEXT PRIMARY KEY)")?;
    // NULL means a database must exist, including every pre-migration child.
    // A missing durable history must never be mistaken for an unopened child.
    if !connection.column_exists(None, "children", "empty_epoch")? {
        connection.execute_batch("ALTER TABLE children ADD COLUMN empty_epoch TEXT")?;
    }
    Ok(connection)
}
/// The child's timeline database and its WAL sidecars; missing files are fine.
fn remove_timeline_files(root: &Path, parent: &str, id: &str) {
    let path = timeline_path(root, parent, id);
    for file in [
        path.clone(),
        PathBuf::from(format!("{}-wal", path.display())),
        PathBuf::from(format!("{}-shm", path.display())),
    ] {
        if let Err(error) = fs::remove_file(file)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "Failed to remove unreferenced subagent storage");
        }
    }
}

impl SubagentStore {
    #[cfg(test)]
    fn with_residency(max_children: usize, max_bytes: u64, max_catalogs: usize) -> Self {
        assert!(max_children > 0 && max_catalogs > 0);
        let residency = Residency {
            max_children,
            max_bytes,
            max_catalogs,
            ..Residency::default()
        };
        Self {
            residency,
            ..Self::default()
        }
    }

    /// Replay each child as a guarded replacement, never append the same native
    /// transcript to a restored checkpoint a second time. Stored children are
    /// hydrated first so reconciliation always sees canonical rows; an
    /// unavailable child keeps its stored bytes and is skipped during parent
    /// replay. A direct child read reports its storage error, and only an
    /// authoritative complete child read may remove stored rows it lacks.
    pub(crate) fn replay_history(
        &mut self,
        root: Option<&Path>,
        parent: &str,
        events: impl IntoIterator<Item = Result<Value>>,
        scope: SubagentReplay<'_>,
    ) -> Result<Vec<Value>> {
        use crate::providers::api::HistoryCoverage;
        let mut timelines = BTreeMap::<String, (String, Timeline, bool)>::new();
        let mut outputs = Vec::new();
        for envelope in events {
            let envelope = envelope?;
            let provider = envelope["provider"]
                .as_str()
                .context("Subagent provider missing")?;
            let event = &envelope["event"];
            let id = event["id"].as_str().context("Subagent id missing")?;
            if event["type"] == "timeline" {
                let (_, timeline, complete) = timelines
                    .entry(id.to_owned())
                    .or_insert_with(|| (provider.to_owned(), Timeline::new(), true));
                *complete &= event["historyComplete"] == true;
                timeline.append(event["item"].clone(), event);
            } else if event["type"] == "upsert" {
                // Replayed history is never a new run: a deleted child stays deleted.
                let output = match root {
                    Some(root) => self.apply_persisted_event(root, parent, provider, event, false),
                    None => self.apply(parent, provider, event),
                };
                match output {
                    Ok(output) if !output.is_null() => outputs.push(output),
                    Ok(_) => {}
                    Err(error) => {
                        let Some(unavailable) = error
                            .downcast_ref::<SubagentStorageUnavailable>()
                            .filter(|unavailable| scope.skips(unavailable))
                        else {
                            return Err(error);
                        };
                        if unavailable.child.is_none() {
                            return Ok(outputs);
                        }
                        tracing::warn!(%error, "Retaining unavailable subagent descriptor during history replay");
                    }
                }
            }
        }
        for (id, (provider, mut replacement, complete)) in timelines {
            if root.is_some() {
                self.release_excess();
            }
            let key = (parent.to_owned(), id.clone());
            let stored = match root {
                Some(root) => {
                    if let Err(error) = self.ensure_parent(root, parent, true) {
                        if matches!(scope, SubagentReplay::Parent)
                            && error.is::<SubagentStorageUnavailable>()
                        {
                            return Ok(outputs);
                        }
                        return Err(error);
                    }
                    if self.tombstoned(parent, &id) {
                        continue;
                    }
                    match self.ensure_child(root, parent, &id) {
                        Ok(stored) => stored,
                        Err(error)
                            if error.downcast_ref().is_some_and(|error| scope.skips(error)) =>
                        {
                            continue;
                        }
                        Err(error) => return Err(error),
                    }
                }
                None => self.timelines.contains_key(&key),
            };
            let coverage = if complete {
                HistoryCoverage::Complete
            } else {
                HistoryCoverage::Unverified
            };
            let removal = matches!(
                scope,
                SubagentReplay::Child {
                    authoritative: true,
                    ..
                }
            ) && coverage == HistoryCoverage::Complete;
            if stored && !replacement.reconcile_history(&self.timelines[&key], coverage, removal)? {
                tracing::warn!(
                    parent_id = parent,
                    subagent_id = id,
                    "Retaining canonical subagent history: replay does not cover stored rows"
                );
                continue;
            }
            if let Some(root) = root {
                replacement.persist(&timeline_path(root, parent, &id), &identity(parent, &id))?;
                if !stored {
                    self.catalog(root, parent)?
                        .prepare_cached(INSERT_CHILD)?
                        .execute([&id])?;
                    self.index_child(parent, &id);
                }
            }
            // Existing projected-timeline consumers detect the new epoch and
            // refetch. No new protocol kind or thousands of duplicate rows.
            if let Some(row) = replacement.rows.last() {
                outputs.push(
                    json!({"type":"timeline","parentAgentId":parent,"subagentId":id,
                    "provider":provider,"row":row,"epoch":replacement.epoch()}),
                );
            }
            let bytes: u64 = match root {
                Some(_) => replacement.rows.iter().map(storage::encoded_bytes).sum(),
                None => 0,
            };
            self.timelines.insert(key.clone(), replacement);
            if root.is_some() {
                self.residency.admit(key, bytes);
            }
        }
        if root.is_some() {
            self.release_excess();
        }
        Ok(outputs)
    }

    /// Descriptors of one persisted parent, indexing its catalog on first use,
    /// plus every cataloged child whose descriptor is unreadable. A non-empty
    /// second list means the descriptor list is incomplete. Child histories are
    /// not hydrated.
    pub fn list_persisted(
        &mut self,
        root: &Path,
        parent: &str,
    ) -> Result<(Vec<Value>, Vec<SubagentStorageUnavailable>)> {
        self.list_view(root, parent, None)
    }

    pub(crate) fn list_view(
        &mut self,
        root: &Path,
        parent: &str,
        view: Option<&str>,
    ) -> Result<(Vec<Value>, Vec<SubagentStorageUnavailable>)> {
        self.ensure_parent(root, parent, false)?;
        self.release_excess();
        Ok((
            self.list_for_view(parent, view),
            self.unreadable_children(parent),
        ))
    }

    /// Descriptors across persisted parents, plus every parent catalog or child
    /// descriptor that could not be read. A non-empty second list means the
    /// descriptor list is incomplete; one failure never hides other parents.
    /// A recorded catalog failure is reported again without re-reading it; the
    /// parent's own access (listing, fetch, write) retries.
    pub fn list_persisted_parents<'a>(
        &mut self,
        root: &Path,
        parents: impl IntoIterator<Item = &'a str>,
    ) -> (Vec<Value>, Vec<SubagentStorageUnavailable>) {
        let mut listed = HashSet::new();
        let mut failures = Vec::new();
        for parent in parents {
            let failure = self.unavailable.get(parent).cloned().or_else(|| {
                self.ensure_parent(root, parent, false).err().map(|error| {
                    error
                        .downcast_ref::<SubagentStorageUnavailable>()
                        .map_or_else(|| format!("{error:#}"), |error| error.reason.clone())
                })
            });
            match failure {
                Some(reason) => {
                    failures.push(SubagentStorageUnavailable::new(parent, None, reason))
                }
                None => {
                    failures.extend(self.unreadable_children(parent));
                    listed.insert(parent);
                }
            }
        }
        self.release_excess();
        let subagents = listed
            .into_iter()
            .filter_map(|parent| self.descriptors.get(parent))
            .flatten()
            .cloned()
            .collect();
        (subagents, failures)
    }

    /// One page of a persisted child's history. A hydrated child is paged in
    /// memory; otherwise only row metadata and the selected rows are read from
    /// SQLite, and nothing is hydrated or retained.
    pub fn fetch_persisted(
        &mut self,
        root: &Path,
        parent: &str,
        id: &str,
        options: &Value,
    ) -> Result<Value> {
        self.read_persisted(root, parent, id, |timeline| timeline.page(options))
    }

    pub(in crate::agent) fn read_persisted<T>(
        &mut self,
        root: &Path,
        parent: &str,
        id: &str,
        read: impl FnOnce(&Timeline) -> Result<T>,
    ) -> Result<T> {
        if !(self.ensure_parent(root, parent, false)? && self.cataloged(parent, id)?) {
            bail!("Unknown agent '{parent}\0{id}'");
        }
        if let ChildStorage::Empty(epoch) = &self.catalogs[parent].children[id] {
            let result = read(&Timeline {
                epoch: epoch.clone(),
                ..Timeline::new()
            });
            self.release_excess();
            return result;
        }
        let key = (parent.to_owned(), id.to_owned());
        let result = if self.residency.children.contains_key(&key) {
            self.residency.touch(&key);
            read(&self.timelines[&key])
        } else {
            storage::open_saved(&timeline_path(root, parent, id), &identity(parent, id))
                .and_then(|timeline| read(&timeline))
                .map_err(|error| {
                    let reason = format!("{error:#}");
                    tracing::warn!(parent_id = parent, subagent_id = id, error = %reason, "Subagent history unavailable; stored files retained");
                    unavailable(parent, Some(id), reason)
                })
        };
        self.release_excess();
        result
    }

    /// Inactive release: drop a parent's hydrated children and its catalog
    /// connection. Descriptors stay indexed; history reloads on demand.
    pub fn release_parent(&mut self, parent: &str) {
        let keys: Vec<_> = self
            .residency
            .children
            .keys()
            .filter(|(owner, _)| owner == parent)
            .cloned()
            .collect();
        for key in keys {
            if self
                .timelines
                .get(&key)
                .is_some_and(|timeline| timeline.storage_dirty)
            {
                continue;
            }
            self.residency.evict(&key);
            self.timelines.remove(&key);
        }
        if let Some(catalog) = self.catalogs.get_mut(parent) {
            catalog.connection = None;
        }
        self.open_catalogs.remove(parent);
    }

    /// Called on a blocking worker. Parent event commits serialize these changes;
    /// only the touched projected row or descriptor is written, never its siblings.
    /// A live provider event; `Value::Null` when deleted or unchanged.
    pub fn apply_persisted(
        &mut self,
        root: &Path,
        parent: &str,
        provider: &str,
        event: &Value,
    ) -> Result<Value> {
        self.apply_persisted_event(root, parent, provider, event, true)
    }

    /// `live`: the provider reports this now (not replayed history). Only a
    /// live `running` upsert of a deleted child is a new run that lifts its
    /// tombstone. Dropped or unchanged events return `Value::Null`.
    pub fn apply_persisted_event(
        &mut self,
        root: &Path,
        parent: &str,
        provider: &str,
        event: &Value,
        live: bool,
    ) -> Result<Value> {
        self.ensure_parent(root, parent, true)?;
        let id = event["id"]
            .as_str()
            .context("Provider subagent event missing id")?;
        if self.tombstoned(parent, id) {
            if !(live && event["type"] == "upsert" && event["status"] == "running") {
                return Ok(Value::Null);
            }
            self.catalog(root, parent)?
                .prepare_cached("DELETE FROM tombstones WHERE id=?1")?
                .execute([id])?;
            self.catalogs
                .get_mut(parent)
                .expect("indexed subagent catalog")
                .tombstones
                .remove(id);
        }
        let output = match event["type"].as_str() {
            Some("timeline") => self.append_child(root, parent, provider, id, event),
            Some("codex_moderation") if live => {
                self.redact_child(root, parent, provider, id, event)
            }
            Some("upsert") => self.upsert_child(root, parent, provider, id, event, live),
            Some("remove") => self.remove_child(root, parent, provider, id, event),
            _ => Err(anyhow!("Unknown provider subagent event")),
        };
        self.release_excess();
        output
    }

    /// A resumed OMP runtime's live roster disambiguates cached launch
    /// receipts, including children whose launch never reached the transcript.
    pub fn reconcile_roster(
        &mut self,
        root: Option<&Path>,
        parent: &str,
        provider: &str,
        active_ids: &Value,
    ) -> Result<Vec<Value>> {
        let active: HashSet<&str> = active_ids
            .as_array()
            .and_then(|ids| ids.iter().map(Value::as_str).collect())
            .context("Provider subagent roster missing IDs")?;
        if let Some(root) = root
            && !self.ensure_parent(root, parent, false)?
        {
            return Ok(Vec::new());
        }
        let missing: Vec<_> = self
            .descriptors
            .get(parent)
            .into_iter()
            .flatten()
            .filter(|child| child["provider"] == provider && child["status"] == "running")
            // OMP's roster contains only direct children, not their own tasks.
            .filter(|child| active.is_empty() || child["parentSubagentId"].is_null())
            .filter_map(|child| child["id"].as_str().filter(|id| !active.contains(id)))
            .map(str::to_owned)
            .collect();
        missing
            .into_iter()
            .map(|id| {
                let event = json!({"type":"upsert","id":id,"status":"canceled"});
                match root {
                    Some(root) => self.apply_persisted_event(root, parent, provider, &event, true),
                    None => self.apply(parent, provider, &event),
                }
            })
            .collect()
    }

    fn tombstoned(&self, parent: &str, id: &str) -> bool {
        self.catalogs
            .get(parent)
            .is_some_and(|catalog| catalog.tombstones.contains(id))
    }

    /// User deletion of finished children: each catalog row is replaced by a
    /// tombstone in one transaction, then the child's history files are
    /// removed. Running, unknown and unreadable children are skipped with a
    /// reason (`running`, `unknown`, `unavailable`) and left untouched.
    pub fn delete_persisted(
        &mut self,
        root: &Path,
        parent: &str,
        ids: &[String],
    ) -> Result<SubagentDeletionResult> {
        let mut deleted = Vec::new();
        let mut skipped = Vec::new();
        let indexed = self.ensure_parent(root, parent, false)?;
        let mut seen = HashSet::new();
        for id in ids {
            if !seen.insert(id.as_str()) {
                continue;
            }
            let reason = if !indexed {
                Some("unknown")
            } else {
                match self.cataloged(parent, id) {
                    Err(_) => Some("unavailable"),
                    Ok(false) => Some("unknown"),
                    Ok(true)
                        if self
                            .get(parent, id)
                            .is_some_and(|d| d["status"] == "running") =>
                    {
                        Some("running")
                    }
                    Ok(true) => None,
                }
            };
            if let Some(reason) = reason {
                skipped.push((id.clone(), reason.to_owned()));
                continue;
            }
            let connection = self.catalog(root, parent)?;
            let result = (|| {
                let transaction = connection.transaction()?;
                transaction.execute("DELETE FROM children WHERE id=?1", [id])?;
                transaction.execute(
                    "INSERT INTO tombstones(id) VALUES (?1) ON CONFLICT(id) DO NOTHING",
                    [id],
                )?;
                transaction.commit()
            })();
            if let Err(error) = result {
                tracing::warn!(parent_id = parent, subagent_id = id, %error, "Failed to delete subagent");
                skipped.push((id.clone(), "unavailable".to_owned()));
                continue;
            }
            let catalog = self
                .catalogs
                .get_mut(parent)
                .expect("indexed subagent catalog");
            catalog.children.remove(id);
            catalog.tombstones.insert(id.clone());
            if let Some(descriptors) = self.descriptors.get_mut(parent) {
                descriptors.retain(|descriptor| descriptor["id"] != id.as_str());
            }
            let key = (parent.to_owned(), id.clone());
            self.residency.evict(&key);
            self.timelines.remove(&key);
            remove_timeline_files(root, parent, id);
            deleted.push(id.clone());
        }
        self.release_excess();
        Ok(SubagentDeletionResult { deleted, skipped })
    }

    /// Appending needs the hydrated child (identity merges, sequence window).
    /// A child over the residency budget is released again after this write.
    fn append_child(
        &mut self,
        root: &Path,
        parent: &str,
        provider: &str,
        id: &str,
        event: &Value,
    ) -> Result<Value> {
        if !self.ensure_child(root, parent, id)? {
            self.create_child(root, parent, id)?;
        }
        let key = (parent.to_owned(), id.to_owned());
        let timeline = self
            .timelines
            .get_mut(&key)
            .expect("hydrated subagent timeline");
        let row = timeline.append_persisted(
            &timeline_path(root, parent, id),
            &identity(parent, id),
            limit_item_content(event["item"].clone()),
            event,
        )?;
        let output = json!({"type":"timeline","parentAgentId":parent,"subagentId":id,"provider":provider,"row":row,"epoch":timeline.epoch()});
        self.residency
            .grow(&key, storage::encoded_bytes(&output["row"]));
        Ok(output)
    }

    fn redact_child(
        &mut self,
        root: &Path,
        parent: &str,
        provider: &str,
        id: &str,
        event: &Value,
    ) -> Result<Value> {
        if !self.ensure_child(root, parent, id)? {
            self.create_child(root, parent, id)?;
        }
        let key = (parent.to_owned(), id.to_owned());
        let timeline = self
            .timelines
            .get_mut(&key)
            .expect("hydrated subagent timeline");
        let path = timeline_path(root, parent, id);
        let identity = identity(parent, id);
        if timeline
            .reconcile_message(event, Some((&path, &identity)))?
            .is_none()
        {
            return Ok(Value::Null);
        }
        let output = super::subagent_replacement(parent, provider, id, timeline);
        self.residency
            .admit(key, timeline.rows.iter().map(storage::encoded_bytes).sum());
        Ok(output)
    }

    /// Descriptor changes never hydrate or rewrite the child's history. The
    /// catalog row is durable before the descriptor is published in memory.
    fn upsert_child(
        &mut self,
        root: &Path,
        parent: &str,
        provider: &str,
        id: &str,
        event: &Value,
        live: bool,
    ) -> Result<Value> {
        let cataloged = self.cataloged(parent, id)?;
        let Some(descriptor) = self.changed_descriptor(parent, provider, id, event, live) else {
            return Ok(Value::Null);
        };
        let encoded = serde_json::to_string(&descriptor)?;
        let empty_epoch = (!cataloged).then(|| uuid::Uuid::new_v4().to_string());
        self.catalog(root, parent)?
            .prepare_cached(UPSERT_CHILD)?
            .execute(params![id, encoded, empty_epoch])?;
        if let Some(epoch) = empty_epoch {
            self.catalogs
                .get_mut(parent)
                .expect("indexed catalog")
                .children
                .insert(id.to_owned(), ChildStorage::Empty(epoch));
        }
        self.store_descriptor(descriptor.clone());
        Ok(json!({"type":"upsert","subagent":descriptor}))
    }

    /// Explicit provider removal deletes the catalog row first, then the files.
    fn remove_child(
        &mut self,
        root: &Path,
        parent: &str,
        provider: &str,
        id: &str,
        event: &Value,
    ) -> Result<Value> {
        self.catalog(root, parent)?
            .prepare_cached("DELETE FROM children WHERE id=?1")?
            .execute([id])?;
        if let Some(catalog) = self.catalogs.get_mut(parent) {
            catalog.children.remove(id);
        }
        self.residency.evict(&(parent.to_owned(), id.to_owned()));
        let output = self.apply(parent, provider, event)?;
        remove_timeline_files(root, parent, id);
        Ok(output)
    }

    /// The first live row keeps the empty page's epoch so existing readers
    /// can append it without a reset. Persist before clearing the catalog marker.
    fn create_child(&mut self, root: &Path, parent: &str, id: &str) -> Result<()> {
        let mut timeline = Timeline::new();
        if let Some(ChildStorage::Empty(epoch)) = self.catalogs[parent].children.get(id) {
            timeline.epoch.clone_from(epoch);
        }
        timeline.persist(&timeline_path(root, parent, id), &identity(parent, id))?;
        self.catalog(root, parent)?
            .prepare_cached(INSERT_CHILD)?
            .execute([id])?;
        self.index_child(parent, id);
        let key = (parent.to_owned(), id.to_owned());
        self.timelines.insert(key.clone(), timeline);
        self.residency.admit(key, 0);
        Ok(())
    }

    /// Index a persisted parent once. Failures are scoped to this parent, leave
    /// no partial state, and never replace or delete the stored files.
    /// `Ok(false)`: the parent has no catalog (and `create` was not requested).
    fn ensure_parent(&mut self, root: &Path, parent: &str, create: bool) -> Result<bool> {
        if self.catalogs.contains_key(parent) {
            return Ok(true);
        }
        match self.index_parent(root, parent, create) {
            Ok(indexed) => {
                self.unavailable.remove(parent);
                Ok(indexed)
            }
            Err(error) => {
                self.delete_parent(parent);
                let reason = format!("{error:#}");
                tracing::warn!(parent_id = parent, error = %reason, "Subagent catalog unavailable; stored files retained");
                self.unavailable.insert(parent.to_owned(), reason.clone());
                Err(unavailable(parent, None, reason))
            }
        }
    }

    /// A missing catalog is created empty only when `create` is requested.
    /// Only descriptors are retained; child histories hydrate on demand.
    fn index_parent(&mut self, root: &Path, parent: &str, create: bool) -> Result<bool> {
        let directory = root.join(parent);
        let catalog = directory.join("index.sqlite3");
        if !catalog.try_exists()? {
            if !create {
                return Ok(false);
            }
            fs::create_dir_all(&directory)?;
            let file = tempfile::NamedTempFile::new_in(&directory)?;
            let mut connection = Connection::open(file.path())?;
            connection.pragma_update(None, "synchronous", "FULL")?;
            let transaction = connection.transaction()?;
            transaction.execute_batch("CREATE TABLE identity(version INTEGER NOT NULL, parent_id TEXT NOT NULL); CREATE TABLE children(id TEXT PRIMARY KEY, descriptor TEXT, empty_epoch TEXT);")?;
            transaction.execute("INSERT INTO identity VALUES (1, ?1)", [parent])?;
            transaction.commit()?;
            drop(connection);
            file.as_file().sync_all()?;
            file.persist_noclobber(&catalog)
                .map_err(|error| error.error)?;
            #[cfg(unix)]
            File::open(&directory)?.sync_all()?;
        }
        let connection = open_catalog(&catalog, parent)?;
        let mut descriptors = Vec::new();
        let mut children = HashMap::new();
        {
            let mut statement = connection
                .prepare("SELECT id, descriptor, empty_epoch FROM children ORDER BY rowid")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                let descriptor = (|| -> Result<Option<Value>> {
                    let Some(encoded) = row.get::<_, Option<String>>(1)? else {
                        return Ok(None);
                    };
                    let descriptor: Value = serde_json::from_str(&encoded)?;
                    ensure!(
                        descriptor["id"] == id.as_str() && descriptor["parentAgentId"] == parent,
                        "Subagent descriptor identity mismatch"
                    );
                    Ok(Some(descriptor))
                })();
                match descriptor {
                    Ok(descriptor) => {
                        descriptors.extend(descriptor);
                        let storage = match row.get::<_, Option<String>>(2)? {
                            Some(epoch) => ChildStorage::Empty(epoch),
                            None => ChildStorage::Stored,
                        };
                        children.insert(id, storage);
                    }
                    // The row stays as stored; this child alone refuses reads and writes.
                    Err(error) => {
                        let reason = format!("{error:#}");
                        tracing::warn!(parent_id = parent, subagent_id = id, error = %reason, "Subagent descriptor unreadable; catalog row retained");
                        children.insert(id, ChildStorage::Unavailable(reason));
                    }
                }
            }
        }
        let tombstones = {
            let mut statement = connection.prepare("SELECT id FROM tombstones")?;
            let ids = statement.query_map([], |row| row.get::<_, String>(0))?;
            ids.collect::<rusqlite::Result<HashSet<String>>>()?
        };
        self.delete_parent(parent);
        self.descriptors.insert(parent.to_owned(), descriptors);
        self.open_catalogs.insert(parent.to_owned());
        let used = self.residency.tick();
        self.catalogs.insert(
            parent.to_owned(),
            Catalog {
                children,
                tombstones,
                connection: Some(connection),
                used,
            },
        );
        // Keep bulk workspace indexing bounded to the small open-catalog set.
        self.release_excess();
        Ok(true)
    }

    /// `Ok(false)`: the indexed catalog has no such child. A child whose
    /// descriptor row is unreadable refuses every read and write.
    fn cataloged(&self, parent: &str, id: &str) -> Result<bool> {
        match self
            .catalogs
            .get(parent)
            .context("Subagent catalog not indexed")?
            .children
            .get(id)
        {
            None => Ok(false),
            Some(ChildStorage::Unavailable(reason)) => {
                Err(unavailable(parent, Some(id), reason.clone()))
            }
            Some(_) => Ok(true),
        }
    }

    fn unreadable_children(&self, parent: &str) -> Vec<SubagentStorageUnavailable> {
        let mut unreadable: Vec<_> = self
            .catalogs
            .get(parent)
            .into_iter()
            .flat_map(|catalog| catalog.children.iter())
            .filter_map(|(id, storage)| match storage {
                ChildStorage::Unavailable(reason) => Some(SubagentStorageUnavailable::new(
                    parent,
                    Some(id.as_str()),
                    reason.clone(),
                )),
                _ => None,
            })
            .collect();
        unreadable.sort_by(|left, right| left.child.cmp(&right.child));
        unreadable
    }

    /// Hydrate one child for a write or replay. `Ok(false)` means the
    /// child has no body yet. A missing or unreadable database is reported,
    /// never replaced by an empty timeline that a later write would persist.
    fn ensure_child(&mut self, root: &Path, parent: &str, id: &str) -> Result<bool> {
        if !self.cataloged(parent, id)?
            || matches!(self.catalogs[parent].children[id], ChildStorage::Empty(_))
        {
            return Ok(false);
        }
        let key = (parent.to_owned(), id.to_owned());
        if self.timelines.contains_key(&key) {
            self.residency.touch(&key);
            return Ok(true);
        }
        let path = timeline_path(root, parent, id);
        let loaded = path
            .try_exists()
            .map_err(anyhow::Error::from)
            .and_then(|exists| {
                ensure!(
                    exists,
                    "Subagent timeline database missing: {}",
                    path.display()
                );
                storage::load_measured(&path, &identity(parent, id))
            });
        let (timeline, bytes) = loaded.map_err(|error| {
            let reason = format!("{error:#}");
            tracing::warn!(parent_id = parent, subagent_id = id, error = %reason, "Subagent history unavailable; stored files retained");
            unavailable(parent, Some(id), reason)
        })?;
        self.timelines.insert(key.clone(), timeline);
        self.residency.admit(key, bytes);
        Ok(true)
    }

    fn index_child(&mut self, parent: &str, id: &str) {
        self.catalogs
            .get_mut(parent)
            .expect("indexed subagent catalog")
            .children
            .insert(id.to_owned(), ChildStorage::Stored);
    }

    /// The parent's catalog connection, reopened (and re-verified) after release.
    fn catalog(&mut self, root: &Path, parent: &str) -> Result<&mut Connection> {
        let used = self.residency.tick();
        let catalog = self
            .catalogs
            .get_mut(parent)
            .context("Subagent catalog not indexed")?;
        catalog.used = used;
        if catalog.connection.is_none() {
            let connection = open_catalog(&root.join(parent).join("index.sqlite3"), parent)
                .map_err(|error| unavailable(parent, None, format!("{error:#}")))?;
            catalog.connection = Some(connection);
            self.open_catalogs.insert(parent.to_owned());
        }
        Ok(catalog.connection.as_mut().expect("open subagent catalog"))
    }

    /// Evict least-recently used children until both the count and byte limits
    /// hold, including the child just used when it alone exceeds the byte
    /// limit, and close idle catalogs. Every evicted child is durable (never
    /// `storage_dirty`), so it reloads with the same epoch, rows and sequence
    /// window.
    fn release_excess(&mut self) {
        while self.residency.exceeded() {
            let Some(key) = self
                .residency
                .children
                .iter()
                .filter(|(key, _)| {
                    self.timelines
                        .get(*key)
                        .is_none_or(|timeline| !timeline.storage_dirty)
                })
                .min_by_key(|(_, resident)| resident.used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.residency.evict(&key);
            self.timelines.remove(&key);
        }
        while self.open_catalogs.len() > self.residency.max_catalogs {
            let oldest = self
                .open_catalogs
                .iter()
                .min_by_key(|parent| self.catalogs.get(*parent).map(|catalog| catalog.used))
                .cloned();
            let Some(parent) = oldest else { break };
            self.open_catalogs.remove(&parent);
            if let Some(catalog) = self.catalogs.get_mut(&parent) {
                catalog.connection = None;
            }
        }
    }
}

#[cfg(test)]
#[path = "subagent_storage_tests.rs"]
mod tests;
