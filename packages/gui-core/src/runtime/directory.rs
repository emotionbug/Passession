//! Per-host project/workspace/agent directory (Flutter `AppStore._refreshUntilCurrent`,
//! `_refreshHost`, `_hydrateDirectory`, `_allPages`, `_event`, `_scheduleResync`,
//! `_syncMaintenance`, `_markChildTabOpen`).
//!
//! Partial hydration: the event feed is installed before any baseline, then the three lists
//! hydrate independently. A failed list keeps its last complete rows and reports in
//! `listErrors`; updates for a list still hydrating are queued in arrival order and applied
//! after its baseline. A new connection admitted during an old refresh schedules one more
//! pass. Only that pass reinstalls the directory feeds: there is no gap-free feed replay.
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};

use super::{Conn, Core, Host, hosts, requests, store};
use crate::{
    CoreError, DirectoryAgents, DirectorySnapshot, ids, protocol::response_error, storage::Replica,
};

const EVENTS: [&str; 13] = [
    "project.update",
    "providers_snapshot_update",
    "agent_attention_required",
    "terminal_attention_required",
    "agent_permission_request",
    "agent_permission_resolved",
    "agent.provider_subagents.update",
    "checkout_status_update",
    "script_status_update",
    "status.server_info",
    "workspace_setup_progress",
    "activity_log",
    "status.daemon_config_changed",
];
const MAINTENANCE_FEATURE: &str = "durableDaemonUpdates";
const MAINTENANCE_EVENT: &str = "daemon.update.maintenance";
const RESYNC_DELAY: Duration = Duration::from_millis(150);
const PAGE: u64 = 200;

#[derive(Default)]
pub(crate) struct Directory {
    projects: IndexedRows,
    workspaces: IndexedRows,
    agents: DirectoryAgents,
    agent_ids: HashMap<Value, RowSlots>,
    cached_at: Option<String>,
    /// Identity of the rows and `cached_at` above, renewed by every change of them; 0 is the
    /// empty directory. Published as `directoryRevision` and used to persist only changed
    /// replicas.
    revision: u64,
    snapshot: Option<Arc<DirectorySnapshot>>,
    pub loading: bool,
    pub hydrating: BTreeSet<&'static str>,
    pub list_errors: BTreeMap<&'static str, CoreError>,
    queued: DeferredUpdates,
    generations: HashMap<&'static str, String>,
    sequences: HashMap<&'static str, i64>,
    refresh_generation: Option<u64>,
    resync_pending: bool,
    resync: Option<tokio::task::AbortHandle>,
    pub maintenance: Option<String>,
}

#[derive(Default)]
struct DeferredUpdates {
    messages: Vec<Value>,
    // A workspace removal may also change projects. Until that entry can run,
    // neither list can overtake it, even if its own baseline is ready.
    joint: bool,
}

enum RowSlots {
    One(usize),
    // A baseline may contain duplicate IDs. Upserts use the first; removals clear all.
    Several(Vec<usize>),
}

impl RowSlots {
    fn first(&self) -> usize {
        self.as_slice()[0]
    }

    fn as_slice(&self) -> &[usize] {
        match self {
            Self::One(slot) => std::slice::from_ref(slot),
            Self::Several(slots) => slots,
        }
    }

    fn as_mut_slice(&mut self) -> &mut [usize] {
        match self {
            Self::One(slot) => std::slice::from_mut(slot),
            Self::Several(slots) => slots,
        }
    }

    fn push(&mut self, slot: usize) {
        match self {
            Self::One(first) => *self = Self::Several(vec![*first, slot]),
            Self::Several(slots) => slots.push(slot),
        }
    }
}

/// An index into the ordered, snapshot-shared project or workspace list.
#[derive(Default)]
struct IndexedRows {
    rows: Arc<Vec<Arc<Value>>>,
    slots: HashMap<Value, RowSlots>,
}

impl IndexedRows {
    fn replace(&mut self, rows: Vec<Value>, key: &str) {
        self.slots.clear();
        self.slots.reserve(rows.len());
        self.rows = Arc::new(
            rows.into_iter()
                .enumerate()
                .map(|(slot, row)| {
                    self.slots
                        .entry(row[key].clone())
                        .and_modify(|slots| slots.push(slot))
                        .or_insert(RowSlots::One(slot));
                    Arc::new(row)
                })
                .collect(),
        );
    }

    fn upsert(&mut self, row: &Value, key: &str) -> bool {
        let id = &row[key];
        if !row.is_object() || id.is_null() {
            return false;
        }
        if let Some(slots) = self.slots.get(id) {
            let slot = slots.first();
            if *self.rows[slot] == *row {
                return false;
            }
            Arc::make_mut(&mut self.rows)[slot] = Arc::new(row.clone());
        } else {
            self.slots
                .insert(id.clone(), RowSlots::One(self.rows.len()));
            Arc::make_mut(&mut self.rows).push(Arc::new(row.clone()));
        }
        true
    }

    fn remove(&mut self, id: &Value) -> bool {
        let Some(removed) = self.slots.remove(id) else {
            return false;
        };
        let removed = removed.as_slice();
        let rows = Arc::make_mut(&mut self.rows);
        if let [slot] = removed {
            rows.remove(*slot);
        } else {
            let mut pending = removed.iter().copied().peekable();
            let mut slot = 0;
            rows.retain(|_| {
                let keep = pending.next_if_eq(&slot).is_none();
                slot += 1;
                keep
            });
        }
        // The published Vec stays dense and ordered. Correct the surviving positions without
        // re-reading their IDs or rebuilding the index. A tail removal shifts nothing.
        if removed[0] < rows.len() {
            for slots in self.slots.values_mut() {
                for slot in slots.as_mut_slice() {
                    *slot -= removed.partition_point(|&removed| removed < *slot);
                }
            }
        }
        true
    }

    fn set_scripts(&mut self, id: &Value, scripts: &Value) -> bool {
        let Some(slots) = self.slots.get(id) else {
            return false;
        };
        let mut changed = false;
        for &slot in slots.as_slice() {
            if self.rows[slot]["scripts"] != *scripts {
                Arc::make_mut(&mut Arc::make_mut(&mut self.rows)[slot])["scripts"] =
                    scripts.clone();
                changed = true;
            }
        }
        changed
    }
}

/// Process-wide, so two equal revisions are the same rows even across replaced hosts.
pub(super) fn next_revision() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Directory {
    pub fn apply_replica(&mut self, replica: Replica) {
        self.projects.replace(replica.projects, "projectId");
        self.workspaces.replace(replica.workspaces, "id");
        self.replace_agents(replica.agents.into_iter().map(Arc::new).collect());
        self.cached_at = replica.cached_at;
        self.changed();
    }

    pub fn projects(&self) -> &[Arc<Value>] {
        &self.projects.rows
    }

    pub fn workspaces(&self) -> &[Arc<Value>] {
        &self.workspaces.rows
    }

    pub fn agents(&self) -> impl Iterator<Item = &Arc<Value>> {
        self.agents.iter()
    }

    /// Pause is a live display hint, not a saved session state.
    pub(super) fn replica_agents(&self) -> impl Iterator<Item = Cow<'_, Value>> {
        self.agents().map(|agent| {
            if agent["ompPaused"] == true {
                Cow::Owned(without_pause(agent))
            } else {
                Cow::Borrowed(agent.as_ref())
            }
        })
    }

    fn clear_pauses(&mut self) {
        let paused: Vec<_> = self
            .agents
            .indexed()
            .filter_map(|(slot, agent)| (agent["ompPaused"] == true).then_some(slot))
            .collect();
        if !paused.is_empty() {
            for slot in paused {
                let row = without_pause(self.agents.row_at(slot));
                self.agents.replace_at(slot, Arc::new(row));
            }
            self.changed();
        }
    }

    fn replace_agents(&mut self, agents: DirectoryAgents) {
        self.agent_ids.clear();
        self.agent_ids.reserve(agents.len());
        for (slot, row) in agents.iter().enumerate() {
            self.agent_ids
                .entry(row["id"].clone())
                .and_modify(|slots| slots.push(slot))
                .or_insert(RowSlots::One(slot));
        }
        self.agents = agents;
    }

    fn agent(&self, id: &Value) -> Option<&Arc<Value>> {
        Some(self.agents.row_at(self.agent_ids.get(id)?.first()))
    }

    fn upsert_agent(&mut self, mut row: Value) -> bool {
        if !row.is_object() || row["id"].is_null() {
            return false;
        }
        if let Some(slots) = self.agent_ids.get(&row["id"]) {
            let slot = slots.first();
            let old = self.agents.row_at(slot);
            if row["project"].is_null() {
                row["project"] = old["project"].clone();
            }
            if **old == row {
                return false;
            }
            self.agents.replace_at(slot, Arc::new(row));
        } else {
            let id = row["id"].clone();
            let slot = self.agents.push(Arc::new(row));
            self.agent_ids.insert(id, RowSlots::One(slot));
        }
        true
    }

    fn update_agent(&mut self, id: &Value, update: impl FnOnce(&mut Arc<Value>) -> bool) -> bool {
        let Some(slots) = self.agent_ids.get(id) else {
            return false;
        };
        let slot = slots.first();
        let mut row = self.agents.row_at(slot).clone();
        if !update(&mut row) {
            return false;
        }
        self.agents.replace_at(slot, row);
        true
    }

    fn remove_agent(&mut self, id: &Value) -> bool {
        match self.agent_ids.remove(id) {
            Some(RowSlots::One(slot)) => self.agents.remove_at(slot),
            Some(RowSlots::Several(slots)) => {
                for slot in slots {
                    self.agents.remove_at(slot);
                }
            }
            None => return false,
        }
        // Keep removals from shifting later agents, but reclaim holes after enough churn.
        if self.agents.slots() > 128.max(self.agents.len() * 2) {
            let compacted = self.agents.iter().cloned().collect();
            self.replace_agents(compacted);
        }
        true
    }

    pub fn cached_at(&self) -> Option<&str> {
        self.cached_at.as_deref()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn snapshot(&mut self) -> Arc<DirectorySnapshot> {
        if self
            .snapshot
            .as_ref()
            .is_none_or(|snapshot| snapshot.revision != self.revision)
        {
            self.snapshot = Some(Arc::new(DirectorySnapshot {
                revision: self.revision,
                cached_at: self.cached_at.clone(),
                projects: self.projects.rows.clone(),
                workspaces: self.workspaces.rows.clone(),
                agents: self.agents.clone(),
            }));
        }
        self.snapshot
            .as_ref()
            .expect("snapshot initialized")
            .clone()
    }

    pub fn has_rows(&self) -> bool {
        !self.projects.rows.is_empty()
            || !self.workspaces.rows.is_empty()
            || !self.agents.is_empty()
    }

    fn changed(&mut self) {
        self.revision = next_revision();
    }

    /// Rows changed, or a baseline completed, now.
    fn mark_cached(&mut self) {
        self.cached_at = Some(ids::now_rfc3339());
        self.changed();
    }
}

fn kind_of(message_type: &str) -> &'static str {
    if message_type.starts_with("agent") {
        "agent"
    } else if message_type.starts_with("project") {
        "project"
    } else {
        "workspace"
    }
}

fn affects_project(message: &Value) -> bool {
    message["type"] == "workspace_update"
        && (message["payload"]["emptyProject"].is_object()
            || !message["payload"]["removedProjectId"].is_null())
}

fn require_success(payload: Value, request_type: &str) -> Result<Value, CoreError> {
    match response_error(&payload, request_type) {
        Some(error) => Err(error),
        None => Ok(payload),
    }
}

// ---------------------------------------------------------------------------------------------
// Refresh

/// Flutter `refreshHost`: a running refresh of an older client hydrates the current one again
/// once it settles instead of handing back a refresh of the old client.
pub(crate) fn refresh_host(core: &Rc<Core>, host: &Rc<Host>) {
    if core.closing.get() || !core.contains(host) || !host.reconnect_enabled() {
        return;
    }
    // Even if the old refresh hasn't settled, requests must wait for the new attempt.
    if host.conn_generation().is_none() {
        hosts::start_attempt(core, host);
    }
    {
        let mut dir = host.dir.borrow_mut();
        if let Some(generation) = dir.refresh_generation {
            dir.resync_pending |= generation != host.generation();
            return;
        }
        dir.refresh_generation = Some(host.generation());
    }
    let core = core.clone();
    let host = host.clone();
    tokio::task::spawn_local(async move {
        while !core.closing.get()
            && core.contains(&host)
            && (host.connecting() || host.conn_generation().is_some())
        {
            {
                let mut dir = host.dir.borrow_mut();
                dir.resync_pending = false;
                if let Some(timer) = dir.resync.take() {
                    timer.abort();
                }
                dir.refresh_generation = Some(host.generation());
            }
            refresh_once(&core, &host).await;
            if !host.dir.borrow().resync_pending {
                break;
            }
        }
        host.dir.borrow_mut().refresh_generation = None;
    });
}

async fn refresh_once(core: &Rc<Core>, host: &Rc<Host>) {
    host.dir.borrow_mut().loading = true;
    *host.error.borrow_mut() = None;
    core.touch();
    let generation = host.generation();
    if let Err(error) = hydrate(core, host).await
        && core.contains(host)
        && host.generation() == generation
    {
        *host.error.borrow_mut() = Some(error);
    }
    {
        let mut dir = host.dir.borrow_mut();
        dir.hydrating.clear();
        dir.loading = false;
        if host.generation() != generation {
            dir.queued = DeferredUpdates::default();
        }
    }
    drain(core, host);
    core.touch();
}

async fn hydrate(core: &Rc<Core>, host: &Rc<Host>) -> Result<(), CoreError> {
    let conn = hosts::connect(core, host).await?;
    let current = || !conn.closed.get() && core.contains(host);
    if !current() {
        return Ok(());
    }
    let actual = conn.server_id();
    if actual.is_empty() {
        return Err(CoreError::new(
            "HOST_IDENTITY",
            "Connected host did not supply a server identity.",
            false,
        ));
    }
    let expected = host.config.borrow()["expectedServerId"]
        .as_str()
        .map(str::to_owned);
    match expected {
        Some(expected) if expected != actual => {
            return Err(CoreError::new(
                "DAEMON_IDENTITY_MISMATCH",
                "Host identity changed. Confirm the new host before replacing this connection.",
                false,
            ));
        }
        Some(_) => {}
        None => {
            let config = {
                let mut config = host.config.borrow_mut();
                config["expectedServerId"] = actual.clone().into();
                config.clone()
            };
            let mut connections = host.connections.borrow_mut();
            if let Some(entry) = connections.iter_mut().find(|c| c["id"] == config["id"]) {
                *entry = config;
            }
        }
    }
    let previous = host.server_id();
    if previous != actual {
        host.set_server_id(&actual);
        core.host_event(
            &actual,
            json!({"type":"host.identity_changed","payload":{"previousHostId":previous,"hostId":actual}}),
        );
    }
    let duplicate = core
        .hosts
        .borrow()
        .iter()
        .find(|other| !Rc::ptr_eq(other, host) && other.server_id() == actual)
        .cloned();
    if let Some(duplicate) = duplicate {
        hosts::merge_into(core, host, &duplicate, &previous).await;
        return Ok(());
    }
    requests::release_internal(core, host);
    {
        let mut dir = host.dir.borrow_mut();
        dir.list_errors.clear();
        dir.hydrating.extend(["project", "workspace", "agent"]);
        dir.queued = DeferredUpdates::default();
    }
    // Explicit-event clients receive these broadcasts only while an owned feed is installed.
    // Establish it before baselines so updates during pagination are queued, not lost.
    let mut events: Vec<Value> = EVENTS.iter().map(|e| Value::from(*e)).collect();
    if conn.supports(MAINTENANCE_FEATURE) {
        events.push(MAINTENANCE_EVENT.into());
    }
    if conn.supports("pluginManagement") {
        events.push("status.plugin_catalog_changed".into());
    }
    if let Err(error) = requests::observe_internal(
        core,
        host,
        json!({"type":"session.events.set_subscription.request","events":events,"notifications":true}),
        "session.events.set_subscription.response",
    )
    .await
    {
        if !current() {
            return Err(error);
        }
        core.error(Some(&actual), error.clone());
        *host.error.borrow_mut() = Some(error);
        // A snapshot is still useful even when its separate live event feed was refused.
    }
    host.dir.borrow_mut().loading = false;
    core.touch();
    let background = conn.supports("backgroundWorkspaces");
    let projects = hydrate_list(core, host, &conn, "project", async {
        let mut snapshot = require_success(
            conn.request(
                json!({"type":"project.list.request"}),
                "project.list.response",
                Some(requests::REQUEST_TIMEOUT),
                None,
                None,
            )
            .await?,
            "project.list.request",
        )?;
        if current() {
            let rows = take_rows(&mut snapshot["projects"]);
            let mut dir = host.dir.borrow_mut();
            dir.projects.replace(rows, "projectId");
            cursor(&mut dir, "project", &snapshot);
        }
        Ok(())
    });
    let workspaces = hydrate_list(core, host, &conn, "workspace", async {
        let rows = observed_pages(
            core,
            host,
            &conn,
            "fetch_workspaces_request",
            "fetch_workspaces_response",
            background,
            "workspace",
        )
        .await?;
        if let Some(rows) = rows {
            host.dir.borrow_mut().workspaces.replace(rows, "id");
        }
        Ok(())
    });
    let agents = hydrate_list(core, host, &conn, "agent", async {
        let rows = observed_pages(
            core,
            host,
            &conn,
            "fetch_agents_request",
            "fetch_agents_response",
            background,
            "agent",
        )
        .await?;
        if let Some(rows) = rows {
            let agents = rows
                .into_iter()
                .map(|row| Arc::new(agent_row(row)))
                .collect();
            host.dir.borrow_mut().replace_agents(agents);
        }
        Ok(())
    });
    tokio::join!(projects, workspaces, agents);
    if !current() {
        return Ok(());
    }
    mark_child_tabs(core, host, &conn);
    #[cfg(not(target_arch = "wasm32"))]
    if host.origin.is_none() && conn.supports("connectedHosts") {
        let (_, snapshot) = requests::observe_internal(
            core,
            host,
            json!({"type":"hosts.list.request","observe":true}),
            "hosts.list.response",
        )
        .await?;
        hosts::discover_routes(core, host, &snapshot["directory"]);
    }
    store::schedule_save(core);
    Ok(())
}

fn take_rows(value: &mut Value) -> Vec<Value> {
    let mut rows = value.as_array_mut().map(std::mem::take).unwrap_or_default();
    rows.retain(Value::is_object);
    rows
}

fn without_pause(agent: &Value) -> Value {
    let mut row = agent.clone();
    row.as_object_mut().expect("agent row").remove("ompPaused");
    row
}

/// Flutter `_agentRow`: the agent object with its project and sync sequence.
fn agent_row(mut entry: Value) -> Value {
    let mut row = if entry["agent"].is_object() {
        let mut row = entry["agent"].take();
        row["project"] = entry["project"].take();
        if let Some(seq) = entry.get_mut("syncSeq") {
            row["syncSeq"] = seq.take();
        }
        row
    } else {
        entry
    };
    // Only a live chat snapshot can authorize Resume. Project the active
    // pause separately so a directory row cannot offer a composer control.
    let paused = row["runtimeInfo"]["extra"]["ompPaused"] == true;
    if let Some(object) = row.as_object_mut() {
        object.remove("liveProviderTasks");
        object.remove("backgroundWorkHistory");
        if paused {
            object.insert("ompPaused".into(), Value::Bool(true));
        } else {
            object.remove("ompPaused");
        }
    }
    if let Some(runtime) = row.get_mut("runtimeInfo").and_then(Value::as_object_mut)
        && let Some(extra) = runtime.get_mut("extra").and_then(Value::as_object_mut)
    {
        let before = extra.len();
        for key in [
            "ompExtensionUi",
            "ompSession",
            "ompPaused",
            "ompPasteAutoFileThreshold",
        ] {
            extra.remove(key);
        }
        if before != 0 && extra.is_empty() {
            runtime.remove("extra");
        }
    }
    row
}

fn cursor(dir: &mut Directory, kind: &'static str, payload: &Value) {
    let sync = &payload["sync"];
    if let Some(generation) = sync["generation"].as_str() {
        dir.generations.insert(kind, generation.to_owned());
    }
    if let Some(seq) = sync["headSeq"].as_f64() {
        dir.sequences.insert(kind, seq as i64);
    }
}

/// One list's baseline (Flutter `_hydrateDirectory`).
async fn hydrate_list(
    core: &Rc<Core>,
    host: &Rc<Host>,
    conn: &Conn,
    kind: &'static str,
    load: impl Future<Output = Result<(), CoreError>>,
) {
    let result = load.await;
    if conn.closed.get() {
        return;
    }
    {
        let mut dir = host.dir.borrow_mut();
        match result {
            Ok(()) => dir.mark_cached(),
            // Retain the last complete list; other baselines publish independently.
            Err(error) => {
                dir.list_errors.insert(kind, error);
            }
        }
        dir.hydrating.remove(kind);
    }
    drain(core, host);
    if core.contains(host) {
        store::schedule_save(core);
        core.touch();
    }
}

/// Subscribes a directory list, then walks every page (Flutter observe + `_allPages`).
async fn observed_pages(
    core: &Rc<Core>,
    host: &Rc<Host>,
    conn: &Rc<Conn>,
    request: &str,
    response: &str,
    background: bool,
    kind: &'static str,
) -> Result<Option<Vec<Value>>, CoreError> {
    let mut message = json!({"type":request,"subscribe":{},"page":{"limit":PAGE}});
    if background {
        message["includeBackground"] = true.into();
    }
    let (id, snapshot) = requests::observe_internal(core, host, message, response).await?;
    let current = || !conn.closed.get() && core.contains(host);
    if !current() {
        requests::release_observation(core, &id);
        return Ok(None);
    }
    let mut snapshot = require_success(snapshot, request)?;
    let mut rows = take_rows(&mut snapshot["entries"]);
    let mut page = snapshot["pageInfo"].take();
    let mut seen = BTreeSet::new();
    while page["hasMore"] == true {
        let next_cursor = page["nextCursor"].as_str().unwrap_or_default();
        if next_cursor.is_empty() || !seen.insert(next_cursor.to_owned()) {
            return Err(CoreError::new(
                "DIRECTORY_CURSOR",
                "Host returned an invalid directory cursor.",
                false,
            ));
        }
        let mut message = json!({"type":request,"page":{"limit":PAGE,"cursor":next_cursor}});
        if background {
            message["includeBackground"] = true.into();
        }
        let mut next = require_success(
            conn.request(
                message,
                response,
                Some(requests::REQUEST_TIMEOUT),
                None,
                None,
            )
            .await?,
            request,
        )?;
        if !current() {
            return Err(CoreError::new(
                "DIRECTORY_CLIENT_CHANGED",
                "Host connection changed during directory pagination.",
                false,
            ));
        }
        rows.extend(take_rows(&mut next["entries"]));
        page = next["pageInfo"].take();
    }
    if !current() {
        return Ok(None);
    }
    cursor(&mut host.dir.borrow_mut(), kind, &snapshot);
    Ok(Some(rows))
}

// ---------------------------------------------------------------------------------------------
// Live updates

fn drain(core: &Rc<Core>, host: &Rc<Host>) {
    let queued = std::mem::take(&mut host.dir.borrow_mut().queued);
    for message in queued.messages {
        directory_event(core, host, Cow::Owned(message));
    }
}

/// Every non-correlated message of the host's connection (Flutter `_event`).
pub(crate) fn on_message(core: &Rc<Core>, host: &Rc<Host>, _conn: &Rc<Conn>, message: &Value) {
    if !core.contains(host) {
        return;
    }
    let kind = message["type"].as_str().unwrap_or_default();
    let payload = &message["payload"];
    match kind {
        #[cfg(not(target_arch = "wasm32"))]
        "hosts.changed" => hosts::discover_routes(core, host, &payload["directory"]),
        MAINTENANCE_EVENT => {
            let id = payload["operationId"].as_str().unwrap_or_default();
            let Some(active) = payload["active"].as_bool() else {
                return;
            };
            if id.is_empty() {
                return;
            }
            let changed = {
                let mut dir = host.dir.borrow_mut();
                let next = if active {
                    Some(id.to_owned())
                } else if dir.maintenance.as_deref() == Some(id) {
                    None
                } else {
                    dir.maintenance.clone()
                };
                let changed = next != dir.maintenance;
                dir.maintenance = next;
                changed
            };
            if changed {
                core.touch();
            }
        }
        "status" if payload["status"] == "server_info" => {
            if payload["serverId"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
            {
                *host.server_info.borrow_mut() = payload.clone();
            }
            sync_maintenance(core, host, payload);
            core.touch();
        }
        "agent_update"
        | "workspace_update"
        | "project.update"
        | "script_status_update"
        | "agent_status"
        | "agent_permission_request"
        | "agent_permission_resolved" => directory_event(core, host, Cow::Borrowed(message)),
        _ => {}
    }
}

/// `server_info` is a full snapshot: an absent `daemonUpdate` ends the pause.
pub(crate) fn sync_maintenance(core: &Rc<Core>, host: &Rc<Host>, info: &Value) {
    if info.as_object().is_none_or(|info| info.is_empty()) {
        return;
    }
    let update = &info["daemonUpdate"];
    let next = (update["active"] == true)
        .then(|| {
            update["operationId"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .filter(|id| !id.is_empty());
    let changed = {
        let mut dir = host.dir.borrow_mut();
        let changed = dir.maintenance != next;
        dir.maintenance = next;
        changed
    };
    if changed {
        core.touch();
    }
}

fn directory_event(core: &Rc<Core>, host: &Rc<Host>, message: Cow<'_, Value>) {
    let message_type = message["type"].as_str().unwrap_or_default();
    let kind = kind_of(message_type);
    let payload = &message["payload"];
    {
        let mut dir = host.dir.borrow_mut();
        // Each baseline completion drains the queue in order. The only
        // cross-list dependency is a workspace event that also touches projects.
        if !dir.hydrating.is_empty() {
            let joint = affects_project(&message);
            if dir.hydrating.contains(kind)
                || (joint && dir.hydrating.contains("project"))
                || (dir.queued.joint && kind != "agent")
            {
                dir.queued.joint |= joint;
                dir.queued.messages.push(message.into_owned());
                return;
            }
        }
        let generation = payload["generation"].as_str();
        let seq = payload["seq"].as_f64().map(|s| s as i64).unwrap_or(0);
        if let (Some(generation), Some(known)) = (generation, dir.generations.get(kind))
            && generation != known.as_str()
        {
            drop(dir);
            schedule_resync(core, host);
            return;
        }
        if seq > 0 && seq <= dir.sequences.get(kind).copied().unwrap_or(0) {
            return;
        }
        if let Some(generation) = generation {
            dir.generations
                .entry(kind)
                .or_insert_with(|| generation.to_owned());
        }
        if seq > 0 {
            dir.sequences.insert(kind, seq);
        }
    }
    let changed = {
        let mut dir = host.dir.borrow_mut();
        let dir = &mut *dir;
        match message_type {
            "agent_update" => {
                if payload["kind"] == "remove" {
                    dir.remove_agent(&payload["agentId"])
                } else {
                    let entry = match message {
                        Cow::Borrowed(_) => payload.clone(),
                        Cow::Owned(mut message) => message["payload"].take(),
                    };
                    dir.upsert_agent(agent_row(entry))
                }
            }
            "agent_status" => {
                let info = &payload["info"];
                info.as_object().is_some_and(|source| {
                    dir.update_agent(&info["id"], |agent| {
                        if !agent.is_object()
                            || source
                                .iter()
                                .all(|(key, value)| agent.get(key) == Some(value))
                        {
                            return false;
                        }
                        let target = Arc::make_mut(agent)
                            .as_object_mut()
                            .expect("directory agent object");
                        for (key, value) in source {
                            if target.get(key) != Some(value) {
                                target.insert(key.clone(), value.clone());
                            }
                        }
                        true
                    })
                })
            }
            "workspace_update" => {
                if payload["kind"] == "remove" {
                    let mut changed = dir.workspaces.remove(&payload["id"]);
                    if payload["emptyProject"].is_object() {
                        changed |= dir.projects.upsert(&payload["emptyProject"], "projectId");
                    }
                    if !payload["removedProjectId"].is_null() {
                        changed |= dir.projects.remove(&payload["removedProjectId"]);
                    }
                    changed
                } else {
                    dir.workspaces.upsert(&payload["workspace"], "id")
                }
            }
            "project.update" => {
                if payload["kind"] == "remove" {
                    dir.projects.remove(&payload["projectId"])
                } else {
                    dir.projects.upsert(&payload["project"], "projectId")
                }
            }
            // The list rows carry `pendingPermissions` (sidebar status, attention, badges); the
            // daemon announces requests and resolutions separately from agent snapshots.
            "agent_permission_request" => dir.update_agent(&payload["agentId"], |agent| {
                add_permission(agent, &payload["request"])
            }),
            "agent_permission_resolved" => dir.update_agent(&payload["agentId"], |agent| {
                remove_permission(agent, &payload["requestId"])
            }),
            "script_status_update" => dir
                .workspaces
                .set_scripts(&payload["workspaceId"], &payload["scripts"]),
            _ => false,
        }
    };
    // An update that leaves every row as it was saves nothing and rebuilds nothing; a change
    // renews only this host's revision, so only its replica is serialized again.
    if !changed {
        return;
    }
    host.dir.borrow_mut().mark_cached();
    store::schedule_save(core);
    core.touch();
}

/// Adds a live permission request to an agent row; false when it is already pending.
fn add_permission(agent: &mut Arc<Value>, request: &Value) -> bool {
    if !request.is_object()
        || (!request["id"].is_null()
            && agent["pendingPermissions"]
                .as_array()
                .is_some_and(|pending| pending.iter().any(|entry| entry["id"] == request["id"])))
    {
        return false;
    }
    let agent = Arc::make_mut(agent);
    if !agent["pendingPermissions"].is_array() {
        agent["pendingPermissions"] = json!([]);
    }
    agent["pendingPermissions"]
        .as_array_mut()
        .expect("initialized permissions")
        .push(request.clone());
    true
}

/// Drops a resolved request from an agent row; false when it was not pending.
fn remove_permission(agent: &mut Arc<Value>, request_id: &Value) -> bool {
    if !agent["pendingPermissions"]
        .as_array()
        .is_some_and(|pending| pending.iter().any(|entry| entry["id"] == *request_id))
    {
        return false;
    }
    Arc::make_mut(agent)["pendingPermissions"]
        .as_array_mut()
        .expect("existing permissions")
        .retain(|entry| entry["id"] != *request_id);
    true
}

/// Flutter `_scheduleResync`: a running refresh hydrates again after its current attempt;
/// otherwise one refresh starts 150 ms after the first request, and later requests join it.
pub(crate) fn schedule_resync(core: &Rc<Core>, host: &Rc<Host>) {
    if host.conn_generation().is_none() {
        return;
    }
    let mut dir = host.dir.borrow_mut();
    if dir.refresh_generation.is_some() {
        dir.resync_pending = true;
        return;
    }
    if dir.resync.is_some() {
        return;
    }
    let core = core.clone();
    let task_host = host.clone();
    let handle = tokio::task::spawn_local(async move {
        tokio::time::sleep(RESYNC_DELAY).await;
        task_host.dir.borrow_mut().resync = None;
        refresh_host(&core, &task_host);
    });
    dir.resync = Some(handle.abort_handle());
}

pub(super) fn connection_lost(host: &Rc<Host>) {
    let mut dir = host.dir.borrow_mut();
    dir.clear_pauses();
    if let Some(timer) = dir.resync.take() {
        timer.abort();
    }
}

/// Flutter `_markChildTabOpen` for saved tabs: an open child session tab carries this client's
/// `paseo.open-agent-tab.<clientId>` label. Opening never clears attention.
fn mark_child_tabs(core: &Rc<Core>, host: &Rc<Host>, conn: &Rc<Conn>) {
    let server_id = host.server_id();
    let label = format!("paseo.open-agent-tab.{}", core.client_id.borrow());
    let targets: BTreeSet<String> = {
        let store = core.store.borrow();
        store
            .layouts
            .values()
            .filter_map(|layout| layout["tabs"].as_array())
            .flatten()
            .filter(|tab| tab["kind"] == "agent" && tab["serverId"] == server_id.as_str())
            .filter_map(|tab| tab["id"].as_str().map(str::to_owned))
            .collect()
    };
    for agent_id in targets {
        let agent_id = Value::String(agent_id);
        let needs_label = {
            let dir = host.dir.borrow();
            dir.agent(&agent_id).is_some_and(|agent| {
                let labels = &agent["labels"];
                (!agent["parentAgentId"].is_null() || !labels["paseo.parent-agent-id"].is_null())
                    && labels[&label] != "true"
            })
        };
        if !needs_label {
            continue;
        }
        let core = core.clone();
        let host = host.clone();
        let conn = conn.clone();
        let label = label.clone();
        tokio::task::spawn_local(async move {
            let result = conn
                .request(
                    json!({"type":"update_agent_request","agentId":agent_id,"labels":{label:"true"}}),
                    "update_agent_response",
                    Some(requests::REQUEST_TIMEOUT),
                    None,
                    None,
                )
                .await
                .and_then(|payload| require_success(payload, "update_agent_request"));
            if let Err(error) = result {
                *host.error.borrow_mut() = Some(error);
                core.touch();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    fn test_host() -> (Rc<Core>, Rc<Host>) {
        let core = Core::new(
            crate::CoreConfig {
                state_dir: std::env::temp_dir(),
                daemon_home: None,
                default_endpoint: None,
                tailnet_key_store: None,
            },
            Arc::new(crate::events::EventQueue::new(Arc::new(|| {}))),
        );
        let config = json!({"id":"host"});
        let host = Host::new(1, config.clone(), "host".into(), None, vec![config], None);
        core.hosts.borrow_mut().push(host.clone());
        (core, host)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn rejected_event_feed_still_hydrates_independent_directory_lists() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (core, host) = test_host();
                let (conn, mut outbound) = hosts::tests::test_connection(&core, &host).await;
                host.dir.borrow_mut().apply_replica(Replica {
                    projects: Vec::new(),
                    workspaces: vec![json!({"id":"cached"})],
                    agents: Vec::new(),
                    cached_at: None,
                });
                let reply = |request: &Value, kind: &str, mut payload: Value| {
                    payload["requestId"] = request["requestId"].clone();
                    if kind == "rpc_error" {
                        payload["requestType"] = request["type"].clone();
                    }
                    requests::handle_message(
                        &core,
                        &host,
                        &conn,
                        json!({"type":kind,"payload":payload}),
                    );
                };
                let daemon = async {
                    let feed = hosts::tests::test_request(&mut outbound).await;
                    assert_eq!(feed["type"], "session.events.set_subscription.request");
                    reply(
                        &feed,
                        "rpc_error",
                        json!({"code":"FEED_UNAVAILABLE","error":"No live feed"}),
                    );
                    for _ in 0..3 {
                        let request = hosts::tests::test_request(&mut outbound).await;
                        match request["type"].as_str().unwrap() {
                            "project.list.request" => reply(&request, "project.list.response",
                                json!({"projects":[{"projectId":"new-project"}]})
                            ),
                            "fetch_workspaces_request" => reply(&request, "rpc_error",
                                json!({"code":"WORKSPACES_UNAVAILABLE","error":"No workspace list"})
                            ),
                            "fetch_agents_request" => reply(&request, "fetch_agents_response",
                                json!({"subscriptionId":"agents","entries":[{"id":"new-agent"}],"pageInfo":{"hasMore":false}})
                            ),
                            kind => panic!("unexpected request: {kind}"),
                        }
                    }
                };
                tokio::join!(refresh_once(&core, &host), daemon);
                let dir = host.dir.borrow();
                assert_eq!(dir.projects()[0]["projectId"], "new-project");
                assert_eq!(dir.workspaces()[0]["id"], "cached");
                assert_eq!(dir.agents().next().unwrap()["id"], "new-agent");
                assert_eq!(dir.list_errors["workspace"].code, "WORKSPACES_UNAVAILABLE");
                assert_eq!(host.error.borrow().as_ref().unwrap().code, "FEED_UNAVAILABLE");
                core.cancel.cancel();
            })
            .await;
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    #[ignore = "timing probe"]
    async fn large_directory_event_burst_probe() {
        const ROWS: usize = 8192;
        const CHANGES: usize = 32;
        tokio::task::LocalSet::new()
            .run_until(async {
                let events: Vec<_> = (ROWS - CHANGES..ROWS)
                    .flat_map(|slot| {
                        let id = format!("id-{slot}");
                        let scripts = json!([{"name":"build","status":"running"}]);
                        let script = json!({"type":"script_status_update","payload":{
                            "workspaceId":id,"scripts":scripts
                        }});
                        [
                            json!({"type":"project.update","payload":{
                                "project":{"projectId":id,"name":"updated"}
                            }}),
                            json!({"type":"workspace_update","payload":{
                                "workspace":{"id":id,"name":"updated"}
                            }}),
                            script.clone(),
                            script,
                        ]
                    })
                    .collect();
                let mut samples = Vec::new();
                for _ in 0..5 {
                    let (core, host) = test_host();
                    let projects = (0..ROWS)
                        .map(|slot| json!({"projectId":format!("id-{slot}"),"name":"original"}))
                        .collect();
                    let workspaces = (0..ROWS)
                        .map(|slot| json!({"id":format!("id-{slot}"),"name":"original"}))
                        .collect();
                    host.dir.borrow_mut().apply_replica(Replica {
                        projects,
                        workspaces,
                        agents: Vec::new(),
                        cached_at: None,
                    });
                    let before = host.dir.borrow_mut().snapshot();
                    let start = std::time::Instant::now();
                    for event in &events {
                        directory_event(&core, &host, Cow::Borrowed(event));
                    }
                    let after = host.dir.borrow_mut().snapshot();
                    samples.push(start.elapsed());

                    assert_ne!(after.revision, before.revision);
                    assert!(after.cached_at.is_some());
                    assert_eq!(after.projects.len(), ROWS);
                    assert_eq!(after.workspaces.len(), ROWS);
                    for slot in 0..ROWS {
                        if slot < ROWS - CHANGES {
                            assert!(Arc::ptr_eq(&before.projects[slot], &after.projects[slot]));
                            assert!(Arc::ptr_eq(
                                &before.workspaces[slot],
                                &after.workspaces[slot]
                            ));
                        } else {
                            let id = format!("id-{slot}");
                            assert_eq!(
                                *after.projects[slot],
                                json!({"projectId":id,"name":"updated"})
                            );
                            assert_eq!(
                                *after.workspaces[slot],
                                json!({"id":id,"name":"updated","scripts":[
                                    {"name":"build","status":"running"}
                                ]})
                            );
                            assert_eq!(before.projects[slot]["name"], "original");
                            assert_eq!(before.workspaces[slot]["name"], "original");
                        }
                    }
                }
                eprintln!("directory event burst ({ROWS} projects/workspaces): {samples:?}");
            })
            .await;
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn indexed_directory_events_preserve_exact_matches_order_and_snapshots() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (core, host) = test_host();
                host.dir.borrow_mut().apply_replica(Replica {
                    projects: vec![
                        json!({"projectId":"old","name":"first"}),
                        json!({"projectId":7}),
                        json!({"projectId":"old","name":"duplicate"}),
                        json!({"projectId":"7"}),
                        json!({"name":"no project ID"}),
                    ],
                    workspaces: vec![
                        json!({"id":"shared"}),
                        json!({"id":7}),
                        json!({"id":"shared","scripts":["running"]}),
                        json!({"id":"7"}),
                        json!({"id":{"opaque":[true,7]}}),
                        json!({"name":"no workspace ID"}),
                    ],
                    agents: Vec::new(),
                    cached_at: None,
                });
                let snapshot = || host.dir.borrow_mut().snapshot();
                let send = |kind, payload| {
                    directory_event(
                        &core,
                        &host,
                        Cow::Owned(json!({"type":kind,"payload":payload})),
                    );
                };
                let before = snapshot();
                send("project.update", json!({"project":{"projectId":7}}));
                send("project.update", json!({"project":{"projectId":null}}));
                send("workspace_update", json!({"kind":"remove","id":"absent"}));
                send(
                    "script_status_update",
                    json!({"workspaceId":"absent","scripts":["running"]}),
                );
                assert!(Arc::ptr_eq(&before, &snapshot()));

                send(
                    "script_status_update",
                    json!({"workspaceId":"shared","scripts":["running"]}),
                );
                let scripted = snapshot();
                assert_eq!(scripted.workspaces[0]["scripts"], json!(["running"]));
                assert!(before.workspaces[0]["scripts"].is_null());
                assert!(Arc::ptr_eq(&before.workspaces[2], &scripted.workspaces[2]));
                send(
                    "workspace_update",
                    json!({"workspace":{"id":"shared","name":"changed"}}),
                );
                send(
                    "project.update",
                    json!({"project":{"projectId":"old","name":"changed"}}),
                );
                let replaced = snapshot();
                assert_eq!(replaced.workspaces[0]["name"], "changed");
                assert!(Arc::ptr_eq(
                    &scripted.workspaces[2],
                    &replaced.workspaces[2]
                ));
                assert_eq!(replaced.projects[0]["name"], "changed");
                assert_eq!(replaced.projects[2]["name"], "duplicate");

                send(
                    "workspace_update",
                    json!({"kind":"remove","id":"shared","emptyProject":{"projectId":"new"},
                        "removedProjectId":"old"}),
                );
                send(
                    "workspace_update",
                    json!({"workspace":{"id":"shared","name":"reinserted"}}),
                );
                send(
                    "project.update",
                    json!({"project":{"projectId":7,"name":"numeric"}}),
                );
                send(
                    "script_status_update",
                    json!({"workspaceId":{"opaque":[true,7]},"scripts":["running"]}),
                );
                send("script_status_update", json!({"scripts":["unusual"]}));
                let removed = snapshot();
                let projects: Vec<_> = removed.projects.iter().map(Arc::as_ref).collect();
                assert_eq!(
                    projects,
                    [
                        &json!({"projectId":7,"name":"numeric"}),
                        &json!({"projectId":"7"}),
                        &json!({"name":"no project ID"}),
                        &json!({"projectId":"new"}),
                    ]
                );
                let workspaces: Vec<_> = removed.workspaces.iter().map(Arc::as_ref).collect();
                assert_eq!(
                    workspaces,
                    [
                        &json!({"id":7}),
                        &json!({"id":"7"}),
                        &json!({"id":{"opaque":[true,7]},"scripts":["running"]}),
                        &json!({"name":"no workspace ID","scripts":["unusual"]}),
                        &json!({"id":"shared","name":"reinserted"}),
                    ]
                );
                send("project.update", json!({"kind":"remove"}));
                send("workspace_update", json!({"kind":"remove","id":null}));
                let after = snapshot();
                assert_eq!(after.workspaces.len(), 4);
                assert_eq!(after.workspaces[3]["id"], "shared");
                assert_eq!(after.projects.len(), 3);
                assert_eq!(after.projects[2]["projectId"], "new");
                assert_eq!(replaced.projects[2]["name"], "duplicate");
            })
            .await;
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn a_joint_removal_orders_both_lists_but_not_agent_updates() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for blocked in ["project", "workspace"] {
                    let (core, host) = test_host();
                    host.dir.borrow_mut().hydrating.extend([blocked, "agent"]);
                    let send = |kind, payload| {
                        directory_event(
                            &core,
                            &host,
                            Cow::Owned(json!({"type":kind,"payload":payload})),
                        );
                    };
                    send(
                        "workspace_update",
                        json!({"kind":"remove","id":"w",
                        "emptyProject":{"projectId":"p","name":"before"}}),
                    );
                    send(
                        "project.update",
                        json!({"project":{"projectId":"p","name":"after"}}),
                    );
                    send(
                        "workspace_update",
                        json!({"workspace":{"id":"w","name":"recreated"}}),
                    );
                    send(
                        "agent_update",
                        json!({"agent":{"id":"a"},"project":{"projectId":"p"}}),
                    );
                    host.dir.borrow_mut().hydrating.remove("agent");
                    drain(&core, &host);
                    {
                        let dir = host.dir.borrow();
                        assert!(dir.workspaces().is_empty() && dir.projects().is_empty());
                        assert_eq!(dir.agents().next().unwrap()["project"]["projectId"], "p");
                    }
                    host.dir.borrow_mut().hydrating.remove(blocked);
                    drain(&core, &host);
                    let dir = host.dir.borrow();
                    assert_eq!(dir.projects()[0]["name"], "after");
                    assert_eq!(dir.workspaces()[0]["name"], "recreated");
                    core.cancel.cancel();
                }
            })
            .await;
    }

    #[test]
    fn upserts_report_only_real_changes() {
        let mut rows = IndexedRows::default();
        rows.replace(vec![json!({"id":"a","v":1})], "id");
        assert!(!rows.upsert(&json!({"id":"a","v":1}), "id"));
        assert!(rows.upsert(&json!({"id":"a","v":2}), "id"));
        assert!(rows.upsert(&json!({"id":"b"}), "id"));
        assert!(!rows.upsert(&json!({"v":3}), "id"));
        assert!(rows.remove(&json!("b")));
        assert_eq!(*rows.rows[0], json!({"id":"a","v":2}));
        let mut directory = Directory::default();
        directory.replace_agents(rows.rows.iter().cloned().collect());
        let mut other = Directory::default();
        let before = directory.snapshot();
        let other_before = other.snapshot();
        assert!(Arc::ptr_eq(&before, &directory.snapshot()));
        assert!(directory.upsert_agent(json!({"id":"a","v":3})));
        directory.changed();
        let after = directory.snapshot();
        assert!(!Arc::ptr_eq(&before, &after));
        assert_eq!(before.agents.iter().next().unwrap()["v"], 2);
        assert_eq!(after.agents.iter().next().unwrap()["v"], 3);
        assert!(Arc::ptr_eq(&other_before, &other.snapshot()));
    }

    #[test]
    fn large_agent_update_shares_unmodified_pages_and_directory_lists() {
        let mut directory = Directory::default();
        directory.replace_agents((0..10_000).map(|id| Arc::new(json!({"id": id}))).collect());
        let before = directory.snapshot();
        let target = json!(9989);
        assert!(directory.update_agent(&target, |row| {
            add_permission(row, &json!({"id":"pending"}))
        }));
        directory.changed();
        let after = directory.snapshot();

        assert!(Arc::ptr_eq(&before.projects, &after.projects));
        assert!(Arc::ptr_eq(&before.workspaces, &after.workspaces));
        assert_eq!(Arc::strong_count(directory.agent(&json!(0)).unwrap()), 1);
        assert_eq!(Arc::strong_count(directory.agent(&json!(9990)).unwrap()), 2);
        let copied_row_refs = before
            .agents
            .iter()
            .filter(|row| Arc::strong_count(row) > 1);
        assert_eq!(copied_row_refs.count(), 15); // Only the updated row's unchanged page neighbors.
        let mut replacements = 0;
        assert!(
            after
                .agents
                .for_each_replacement(&before.agents, |slot, old, new| {
                    replacements += 1;
                    assert!(Arc::ptr_eq(after.agents.row_at(slot), new));
                    assert_eq!(old["id"], target);
                    assert!(old["pendingPermissions"].is_null());
                    assert_eq!(new["pendingPermissions"][0]["id"], "pending");
                })
        );
        assert_eq!(replacements, 1);
        assert!(
            after
                .agents
                .iter()
                .enumerate()
                .all(|(id, row)| row["id"] == id)
        );
    }

    #[test]
    fn replacement_slots_still_address_the_same_agent_after_removals() {
        let mut directory = Directory::default();
        directory.replace_agents((0..70).map(|id| Arc::new(json!({"id": id}))).collect());
        directory.remove_agent(&json!(0));
        directory.remove_agent(&json!(34));
        let before = directory.snapshot();
        assert!(directory.upsert_agent(json!({"id": 38, "updatedAt": "later"})));
        directory.changed();
        let after = directory.snapshot();
        let (slot, row) = before
            .agents
            .indexed()
            .find(|(_, row)| row["id"] == 38)
            .unwrap();
        let mut replacement = None;
        assert!(
            after
                .agents
                .for_each_replacement(&before.agents, |index, old, new| {
                    assert!(Arc::ptr_eq(old, row));
                    replacement = Some((index, new["id"].clone()));
                })
        );
        assert_eq!(replacement, Some((slot, json!(38))));
        assert_eq!(after.agents.row_at(slot)["updatedAt"], "later");
    }

    #[test]
    fn indexed_agent_removal_preserves_order_and_reinsertion_appends() {
        let mut directory = Directory::default();
        directory.replace_agents(
            [
                json!({"id":"b", "project":{"name":"existing"}}),
                json!({"id":"a"}),
                json!({"id":"b", "title":"duplicate"}),
                json!({"id":"c"}),
            ]
            .into_iter()
            .map(Arc::new)
            .collect(),
        );
        assert!(directory.upsert_agent(json!({"id":"b", "title":"changed"})));
        directory.changed();
        let before = directory.snapshot();
        assert_eq!(
            before.agents.iter().next().unwrap()["project"]["name"],
            "existing"
        );
        assert_eq!(before.agents.iter().nth(2).unwrap()["title"], "duplicate");

        assert!(directory.remove_agent(&json!("b")));
        assert!(!directory.remove_agent(&json!("b")));
        assert!(directory.upsert_agent(json!({"id":"b"})));
        directory.changed();
        let after = directory.snapshot();
        let ids: Vec<_> = after
            .agents
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["a", "c", "b"]);
        assert_eq!(before.agents.len(), 4);
    }

    #[test]
    fn agent_compaction_reindexes_live_rows_without_changing_order() {
        let mut directory = Directory::default();
        directory.replace_agents((0..129).map(|id| Arc::new(json!({"id": id}))).collect());
        for id in 0..65 {
            assert!(directory.remove_agent(&json!(id)));
        }
        assert_eq!(directory.agents.slots(), 64);
        assert!(directory.upsert_agent(json!({"id": 70, "title":"after compaction"})));
        assert_eq!(
            directory.agent(&json!(70)).unwrap()["title"],
            "after compaction"
        );
        assert!(
            directory
                .agents()
                .zip(65..129)
                .all(|(row, id)| row["id"] == id)
        );
    }

    #[test]
    fn agent_rows_carry_project_and_sync_sequence() {
        let row = agent_row(json!({"agent":{"id":"a"},"project":{"p":1},"syncSeq":4}));
        assert_eq!(row, json!({"id":"a","project":{"p":1},"syncSeq":4}));
    }

    #[test]
    fn omp_extension_ui_does_not_enter_the_directory_replica() {
        let update = json!({"agent":{"id":"a","runtimeInfo":{"provider":"omp","sessionId":"s",
            "extra":{"otherRuntimeField":"keep","ompExtensionUi":{"statuses":{"x":"live only"}},
                "ompSession":{"computerActive":true},"ompPasteAutoFileThreshold":2000,"ompPaused":true}
        }},"project":{"p":1},"syncSeq":4});
        let row = agent_row(update.clone());
        assert_eq!(
            row["runtimeInfo"]["extra"],
            json!({"otherRuntimeField":"keep"})
        );
        assert_eq!(row["syncSeq"], 4);
        assert!(update["agent"]["runtimeInfo"]["extra"]["ompExtensionUi"].is_object());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn pause_is_live_only_and_clears_on_resume_or_disconnect() {
        let (_core, host) = test_host();
        let update = |paused| {
            agent_row(json!({"agent":{"id":"a","status":"running",
            "runtimeInfo":{"extra":{"ompPaused":paused}}}}))
        };
        host.dir.borrow_mut().upsert_agent(update(true));
        let paused = || host.dir.borrow().agents().next().unwrap()["ompPaused"] == true;
        assert!(paused());
        let cached: Value = serde_json::from_str(&host.replica_contents()).unwrap();
        assert_eq!(cached["agents"][0]["id"], "a");
        assert!(cached["agents"][0].get("ompPaused").is_none());
        assert!(cached["agents"][0]["runtimeInfo"]["extra"].is_null());
        host.dir.borrow_mut().upsert_agent(update(false));
        assert!(!paused());
        host.dir.borrow_mut().upsert_agent(update(true));
        connection_lost(&host);
        assert!(!paused());
    }

    #[test]
    fn live_task_tokens_do_not_enter_the_directory_replica() {
        let entry = json!({"id":"a","liveProviderTasks":[{"token":"live"}]});
        assert_eq!(agent_row(entry.clone()), json!({"id":"a"}));
        assert_eq!(
            agent_row(json!({"agent":entry})),
            json!({"id":"a","project":null})
        );
    }

    #[test]
    fn live_permission_events_keep_the_pending_list_current() {
        let mut agent = Arc::new(json!({"id":"a","status":"running"}));
        let request = json!({"id":"r1","kind":"question"});
        assert!(add_permission(&mut agent, &request));
        assert!(
            !add_permission(&mut agent, &request),
            "a repeated announcement is not a second request"
        );
        assert!(add_permission(&mut agent, &json!({"id":"r2"})));
        assert!(!add_permission(&mut agent, &Value::Null));
        assert!(remove_permission(&mut agent, &json!("r1")));
        assert!(!remove_permission(&mut agent, &json!("r1")));
        assert_eq!(agent["pendingPermissions"], json!([{"id":"r2"}]));
    }
}
