//! The composer's module-level runtime: one per process, independent of mounted panels
//! (Flutter `ChatDrafts.instance` + `ChatDelivery.attach` per client + `CreateHandoffs` +
//! `SentUserMessages`). It owns the draft store, durable send pipelines, host delivery,
//! creation recovery, retained image blobs and shared in-flight provider snapshot requests.
//! The shell feeds it each core event batch (`handle_core_events`) and background signals
//! (`poll_background`). GUI thread only.

use super::attachments::{ImageImportError, SelectedFile};
#[cfg(not(target_arch = "wasm32"))]
use super::blobs::StatFile;
use super::blobs::{BlobJob, BlobResult, BlobStore};
use super::creation::StartingChat;
use super::drafts::*;
use super::i18n::t;
use super::json::*;
use super::state_keys;
use crate::common::{UiContext, UiEffect};
use makepad_widgets::Cx;
use psess_gui_core::{CoreError, CoreEvent, CoreHandle, CoreState};
use psess_gui_platform::ClipboardImage;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Mutex;
use std::time::{Duration, Instant};

thread_local! {
    static SERVICE: RefCell<Option<ComposerService>> = const { RefCell::new(None) };
}

/// Run `f` with the process composer service. Never re-enter from inside `f`.
pub fn with<R>(f: impl FnOnce(&mut ComposerService) -> R) -> R {
    SERVICE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let service = slot.get_or_insert_with(ComposerService::new);
        f(service)
    })
}

pub(super) fn offline_code(code: &str) -> bool {
    matches!(code, "DAEMON_CONNECTION_LOST" | "DAEMON_NOT_CONNECTED")
}

/// What a running send belongs to.
#[derive(Clone, Debug, PartialEq)]
pub enum SendOrigin {
    /// The composer's own pending message (`draft.pending`).
    Pending,
    /// A queue entry (send-now or automatic drain).
    Queue { drain: bool },
}

#[derive(Clone, Debug)]
pub struct SendJob {
    pub host: String,
    pub key: String,
    pub agent_id: String,
    pub message: Value,
    pub origin: SendOrigin,
    /// Panel to notify (`PromptSubmitted`) once the host has the message.
    pub panel: Option<u64>,
}

/// Results the service hands to a specific panel instance.
#[derive(Clone, Debug)]
pub enum PanelNotice {
    /// A send of `message_id` finished (success or failure); clear the panel's spinner.
    SendFinished {
        key: String,
        message_id: String,
        error: Option<String>,
    },
    /// The prompt reached the host: clear attention and stick the timeline to the bottom.
    PromptSubmitted { agent_id: String },
    /// Image blobs stored for a paste/pick/drop.
    ImagesStored {
        token: u64,
        images: Vec<Result<Value, ImageImportError>>,
    },
    /// Dropped/picked paths were inspected.
    #[cfg(not(target_arch = "wasm32"))]
    FilesStat {
        token: u64,
        files: Vec<Result<StatFile, String>>,
    },
    /// An exact receipt check finished.
    CheckFinished {
        key: String,
        message_id: String,
        error: Option<String>,
    },
}

pub(super) enum Pending {
    /// `save_state_flushed`; on success continue with `then`.
    Flush {
        then: AfterFlush,
    },
    /// Send operation envelope.
    Send {
        job: SendJob,
    },
    /// Exact receipt query (`agent.message_receipt.get|dismiss`).
    Receipt {
        host: String,
        key: String,
        id: String,
        dismiss: bool,
        panel: Option<u64>,
    },
    /// Owned session.events subscription for receipt updates.
    ReceiptObservation {
        host: String,
    },
    /// Timeline subscription that wakes the queue drain for one draft key.
    TimelineObservation {
        host: String,
        key: String,
    },
    /// fetch_agent before draining a queue.
    DrainFetch {
        host: String,
        key: String,
    },
    DrainChildren {
        host: String,
        key: String,
    },
    Stop {
        host: String,
        agent_id: String,
    },
    /// Creation lifecycle request.
    Creation {
        draft_key: String,
        step: super::creation::CreationStep,
    },
}

pub(super) enum AfterFlush {
    Send(SendJob),
    Creation { draft_key: String },
    Nothing { panel: Option<u64> },
}

#[derive(Default)]
pub(super) struct HostState {
    pub connected: bool,
    pub server_info: Value,
    /// Bumped on every connection change (Flutter `_lastStatus` comparison).
    pub generation: u64,
}

/// Concurrent consumers share the core response ID, not a single-consumer response
/// route. Each mounted controller/panel still receives the untouched core batch.
#[derive(Default)]
struct ProviderRequests {
    hosts: HashMap<String, HashMap<String, String>>,
}

impl ProviderRequests {
    fn request(&mut self, host: &str, cwd: &str, send: impl FnOnce() -> String) -> String {
        let cwd = super::agent_form::provider_scope(cwd);
        if let Some(id) = self.hosts.get(host).and_then(|requests| requests.get(cwd)) {
            return id.clone();
        }
        let id = send();
        self.hosts
            .entry(host.to_owned())
            .or_default()
            .insert(cwd.to_owned(), id.clone());
        id
    }

    fn finish(&mut self, host: &str, request_id: &str) {
        if let Some(requests) = self.hosts.get_mut(host) {
            requests.retain(|_, id| id.as_str() != request_id);
            if requests.is_empty() {
                self.hosts.remove(host);
            }
        }
    }

    fn reset(&mut self, host: &str) {
        self.hosts.remove(host);
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct SaveDeadline {
    at: Option<Instant>,
    stopped: bool,
}

/// The native worker wakes the GUI at the current deadline. In the browser the
/// application's periodic Makepad timer polls the same deadline.
struct DraftSaveTimer {
    #[cfg(not(target_arch = "wasm32"))]
    deadline: Arc<Mutex<SaveDeadline>>,
    #[cfg(not(target_arch = "wasm32"))]
    worker: std::thread::Thread,
    first: Option<Instant>,
    due: Option<Instant>,
    revision: u64,
}

impl DraftSaveTimer {
    fn new() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        let (deadline, worker) = {
            let deadline = Arc::new(Mutex::new(SaveDeadline::default()));
            let shared = deadline.clone();
            let worker = std::thread::spawn(move || {
                loop {
                    let sleep = {
                        let mut state = shared.lock().unwrap();
                        if state.stopped {
                            return;
                        }
                        match state.at {
                            Some(at) if at <= Instant::now() => {
                                state.at = None;
                                crate::common::wake::DRAFT.raise();
                                None
                            }
                            Some(at) => Some(at.saturating_duration_since(Instant::now())),
                            None => None,
                        }
                    };
                    match sleep {
                        Some(duration) => std::thread::park_timeout(duration),
                        None => std::thread::park(),
                    }
                }
            });
            (deadline, worker.thread().clone())
        };
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            deadline,
            #[cfg(not(target_arch = "wasm32"))]
            worker,
            first: None,
            due: None,
            revision: 0,
        }
    }

    fn schedule(&mut self, revision: u64, now: Instant) {
        if revision == self.revision {
            return;
        }
        self.revision = revision;
        let first = *self.first.get_or_insert(now);
        // Half a second of quiet avoids a write per keystroke. The two-second cap
        // bounds unsaved input during sustained typing without periodic idle polling.
        let due = (now + Duration::from_millis(500)).min(first + Duration::from_secs(2));
        self.due = Some(due);
        #[cfg(not(target_arch = "wasm32"))]
        self.wake_at(Some(due));
    }

    fn cancel(&mut self) {
        self.first = None;
        self.due = None;
        #[cfg(not(target_arch = "wasm32"))]
        self.wake_at(None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn wake_at(&self, at: Option<Instant>) {
        self.deadline.lock().unwrap().at = at;
        self.worker.unpark();
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for DraftSaveTimer {
    fn drop(&mut self) {
        self.deadline.lock().unwrap().stopped = true;
        self.worker.unpark();
    }
}

struct SentAttachments {
    host: String,
    agent: String,
    message: String,
    content: Value,
}

impl SentAttachments {
    fn matches(&self, host: &str, agent: &str, message: &str) -> bool {
        self.host == host && self.agent == agent && self.message == message
    }
}

struct Handoff {
    // A preview from the new-session form cannot authorize sends or controls.
    draft_sent: bool,
    preview: Rc<StartingChat<'static>>,
}

pub struct ComposerService {
    pub(super) core: Option<CoreHandle>,
    pub drafts: DraftStore,
    pub(super) hosts: HashMap<String, HostState>,
    pub(super) pending: HashMap<String, Pending>,
    provider_requests: ProviderRequests,
    pub(super) delivery: HashMap<String, super::delivery::HostDelivery>,
    /// Draft keys with a send in flight → message id (Flutter `sending`/`_activeSendId`).
    pub(super) active_sends: HashMap<String, String>,
    pub(super) creations: HashMap<String, super::creation::DraftCreation>,
    sent: VecDeque<SentAttachments>,
    handoffs: HashMap<String, HashMap<String, Handoff>>,
    handoff_revision: u64,
    pub blobs: BlobStore,
    blob_owners: HashMap<u64, u64>,
    notices: HashMap<u64, Vec<PanelNotice>>,
    pub(super) effects: Vec<UiEffect>,
    revision: u64,
    /// Bumped when a decoded image texture is installed (`texture_revision`).
    texture_revision: u64,
    /// Counts `image_texture` lookups that missed (still decoding); consumers compare it
    /// across their draw to learn they drew a placeholder.
    texture_misses: u64,
    collected: bool,
    next_panel: u64,
    persist_error: Option<String>,
    save_timer: DraftSaveTimer,
    pub(super) last_state: Option<Arc<CoreState>>,
}

impl ComposerService {
    fn new() -> Self {
        Self {
            core: None,
            drafts: DraftStore::default(),
            hosts: HashMap::new(),
            pending: HashMap::new(),
            provider_requests: ProviderRequests::default(),
            delivery: HashMap::new(),
            active_sends: HashMap::new(),
            creations: HashMap::new(),
            sent: VecDeque::new(),
            handoffs: HashMap::new(),
            handoff_revision: 0,
            blobs: BlobStore::new(state_keys::blob_dir()),
            blob_owners: HashMap::new(),
            notices: HashMap::new(),
            effects: Vec::new(),
            revision: 0,
            texture_revision: 0,
            texture_misses: 0,
            collected: false,
            next_panel: 0,
            persist_error: None,
            save_timer: DraftSaveTimer::new(),
            last_state: None,
        }
    }

    pub fn core(&self) -> Option<&CoreHandle> {
        self.core.as_ref()
    }

    /// Join one in-flight provider snapshot request for this host/cwd. Callers
    /// retain the returned ID in their own response maps; never cancel this
    /// shared request when a panel closes. Both success and failure release it.
    pub fn request_providers(&mut self, core: &CoreHandle, host: &str, cwd: &str) -> String {
        self.provider_requests.request(host, cwd, || {
            core.request(
                host,
                json!({"type": "get_providers_snapshot_request", "cwd": cwd}),
                "get_providers_snapshot_response",
            )
        })
    }

    /// Shared service changes. Each draft notifies its own viewers of text edits.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn bump(&mut self) {
        self.revision += 1;
    }

    /// Revision of the installed decoded image textures.
    pub fn texture_revision(&self) -> u64 {
        self.texture_revision
    }

    pub fn texture_misses(&self) -> u64 {
        self.texture_misses
    }

    pub(super) fn note_texture_miss(&mut self) {
        self.texture_misses += 1;
    }

    pub fn allocate_panel(&mut self) -> u64 {
        self.next_panel += 1;
        self.next_panel
    }

    pub fn release_panel(&mut self, panel: u64) {
        self.notices.remove(&panel);
        self.blob_owners.retain(|_, owner| *owner != panel);
    }

    pub fn take_notices(&mut self, panel: u64) -> Vec<PanelNotice> {
        self.notices.remove(&panel).unwrap_or_default()
    }

    /// Effects produced outside a core batch (creation results after a flush, etc.).
    pub fn take_effects(&mut self) -> Vec<UiEffect> {
        std::mem::take(&mut self.effects)
    }

    pub(super) fn notify(&mut self, panel: Option<u64>, notice: PanelNotice) {
        if let Some(panel) = panel {
            self.notices.entry(panel).or_default().push(notice);
            self.bump();
        }
    }

    /// Whether the host has an admitted connection.
    pub fn connected(&self, host: &str) -> bool {
        self.hosts.get(host).is_some_and(|h| h.connected)
    }

    pub fn server_info(&self, host: &str) -> Value {
        self.hosts
            .get(host)
            .map(|h| h.server_info.clone())
            .unwrap_or(Value::Null)
    }

    pub fn supports(&self, host: &str, feature: &str) -> bool {
        self.hosts
            .get(host)
            .is_some_and(|h| get(get(&h.server_info, "features"), feature) == &Value::Bool(true))
    }

    pub fn is_sending(&self, key: &str) -> bool {
        self.active_sends.contains_key(key)
    }

    pub fn active_send(&self, key: &str) -> Option<&str> {
        self.active_sends.get(key).map(String::as_str)
    }

    pub fn persistence_error(&self) -> Option<String> {
        self.drafts
            .persistence_error
            .clone()
            .or_else(|| self.persist_error.clone())
    }

    // ----- sent messages / handoffs (timeline read API) -----

    /// Flutter SentUserMessages.remember (64 entries).
    pub(super) fn remember_sent(&mut self, host: &str, agent_id: &str, message: &Value) {
        let id = s(get(message, "messageId"));
        let images = list_ref(get(message, "images"));
        let attachments = list_ref(get(message, "attachments"));
        if host.is_empty()
            || agent_id.is_empty()
            || id.is_empty()
            || (images.is_empty() && attachments.is_empty())
        {
            return;
        }
        let mut content = json!({"images":images});
        content["attachments"] = Value::Array(
            attachments
                .iter()
                .map(|a| {
                    if a["contextKind"] == "chat_history" {
                        json!({"type":"text","contextKind":"chat_history","title":a["title"]})
                    } else {
                        a.clone()
                    }
                })
                .collect(),
        );
        self.sent.retain(|entry| !entry.matches(host, agent_id, id));
        self.sent.push_back(SentAttachments {
            host: host.to_owned(),
            agent: agent_id.to_owned(),
            message: id.to_owned(),
            content,
        });
        while self.sent.len() > 64 {
            self.sent.pop_front();
        }
    }

    pub(super) fn sent_lookup(
        &self,
        host: &str,
        agent_id: &str,
        client_message_id: &str,
    ) -> Option<Value> {
        self.sent
            .iter()
            .find(|entry| entry.matches(host, agent_id, client_message_id))
            .map(|entry| entry.content.clone())
    }

    pub(super) fn mark_sent(&mut self, host: &str, agent: &str, preview: StartingChat<'_>) {
        self.remember_handoff(host, agent, preview, true);
    }

    pub(in crate::features) fn preview_new_session(
        &mut self,
        host: &str,
        agent: &str,
        preview: StartingChat<'_>,
    ) {
        self.remember_handoff(host, agent, preview, false);
    }

    fn remember_handoff(
        &mut self,
        host: &str,
        agent: &str,
        preview: StartingChat<'_>,
        draft_sent: bool,
    ) {
        self.handoffs.entry(host.to_owned()).or_default().insert(
            agent.to_owned(),
            Handoff {
                draft_sent,
                preview: Rc::new(preview.into_owned()),
            },
        );
        self.handoff_revision += 1;
        self.bump();
    }

    pub fn handoff_active(&self, host: &str, agent: &str) -> bool {
        self.handoffs
            .get(host)
            .and_then(|agents| agents.get(agent))
            .is_some_and(|h| h.draft_sent)
    }

    pub(in crate::features) fn handoff_preview(
        &self,
        host: &str,
        agent: &str,
    ) -> Option<Rc<StartingChat<'static>>> {
        Some(self.handoffs.get(host)?.get(agent)?.preview.clone())
    }

    pub fn clear_handoff(&mut self, host: &str, agent: &str) {
        if let Some(agents) = self.handoffs.get_mut(host)
            && agents.remove(agent).is_some()
        {
            if agents.is_empty() {
                self.handoffs.remove(host);
            }
            self.handoff_revision += 1;
            self.bump();
        }
    }

    pub fn handoff_revision(&self) -> u64 {
        self.handoff_revision
    }

    // ----- core batch -----

    pub fn handle_core_events(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        if self.core.is_none() {
            self.core = Some(ui.core.clone());
        }
        // Host connection state from the batch (Connected/Disconnected) and the published
        // server info.
        let mut touched_hosts: HashSet<String> = HashSet::new();
        let mut closed_hosts: HashSet<String> = HashSet::new();
        for event in &ui.events {
            match event {
                CoreEvent::Connected {
                    host_id,
                    server_info,
                } => {
                    let host = self.hosts.entry(host_id.clone()).or_default();
                    host.connected = true;
                    host.server_info = server_info.clone();
                    host.generation += 1;
                    touched_hosts.insert(host_id.clone());
                }
                CoreEvent::Disconnected { host_id, error } => {
                    let host = self.hosts.entry(host_id.clone()).or_default();
                    host.connected = false;
                    host.generation += 1;
                    touched_hosts.insert(host_id.clone());
                    if error.is_none() {
                        closed_hosts.insert(host_id.clone());
                    }
                }
                _ => {}
            }
        }
        // Bootstrap hosts that connected before this service existed. Later
        // Connected events above already carry the updated server info.
        if self.last_state.is_none() {
            for (host_id, info) in ui.server_infos.iter() {
                let host = self.hosts.entry(host_id.clone()).or_default();
                if host.server_info.is_null() {
                    host.server_info = info.clone();
                }
            }
        }
        if self
            .last_state
            .as_ref()
            .is_none_or(|state| !Arc::ptr_eq(state, &ui.state))
        {
            self.last_state = Some(ui.state.clone());
            for host in list_ref(get(&ui.state, "hosts")) {
                let id = s(get(host, "serverId"));
                if id.is_empty() {
                    continue;
                }
                let entry = match self.hosts.get_mut(id) {
                    Some(entry) => entry,
                    None => self.hosts.entry(id.to_owned()).or_default(),
                };
                let connected = s(get(host, "status")) == "connected";
                if entry.connected != connected && !touched_hosts.contains(id) {
                    entry.connected = connected;
                    entry.generation += 1;
                    touched_hosts.insert(id.to_owned());
                }
                if entry.server_info.is_null() && !get(host, "serverInfo").is_null() {
                    entry.server_info = get(host, "serverInfo").clone();
                }
            }
            if !self.drafts.is_loaded()
                && self.drafts.persistence_error.is_none()
                && let Some(payload) = state_keys::drafts_payload(&ui.state)
            {
                self.drafts.load(payload);
                self.bump();
            }
            if let Some(error) = state_keys::storage_error(&ui.state) {
                self.persist_error = Some(error);
            }
            self.wake_managed_waiters();
        }
        if self.drafts.is_loaded() && !self.collected {
            self.collected = true;
            let keep = self.drafts.referenced_blobs();
            self.blobs.submit(BlobJob::Collect { keep });
        }

        // Reset before panels process connection changes and issue fresh requests.
        // Old responses cannot release a replacement request with a different ID.
        for host in &touched_hosts {
            self.provider_requests.reset(host);
        }
        for event in ui.events.iter() {
            match event {
                CoreEvent::Response {
                    host_id,
                    request_id,
                    result,
                } => {
                    self.provider_requests.finish(host_id, request_id);
                    if let Some(pending) = self.pending.remove(request_id) {
                        self.on_response(cx, host_id, request_id, pending, result.clone());
                    }
                }
                CoreEvent::HostEvent { host_id, event } => self.on_host_event(host_id, event),
                // Agent upserts can wake a held send. Recheck readiness when
                // the queue folded those upserts into an overflow marker.
                CoreEvent::HostResync { host_id } => self.schedule(host_id),
                CoreEvent::Error {
                    host_id: None,
                    error,
                } if error.code.starts_with("STORAGE") || error.code == "INVALID_STATE_KEY" => {
                    self.persist_error = Some(error.message.clone());
                    self.bump();
                }
                _ => {}
            }
        }
        for host in &touched_hosts {
            self.connection_changed(host, closed_hosts.contains(host));
        }
        self.after_mutation();
        ui.effects.append(&mut self.effects);
    }

    /// Ordinary input stays local until the debounce fires. Delivery mutations still
    /// persist and wake delivery immediately; sends retain their explicit flush barrier.
    pub(super) fn after_mutation(&mut self) {
        if self.drafts.drain_changed() {
            self.bump();
        }
        let delivery = self.drafts.drain_delivery_changed();
        if !delivery.is_empty() {
            self.save_pending();
        } else if self.core.is_some() && self.drafts.is_loaded() && !self.drafts.flushed() {
            self.save_timer
                .schedule(self.drafts.revision(), Instant::now());
        }
        for host in delivery {
            self.schedule(&host);
        }
    }

    pub(super) fn save_pending(&mut self) {
        if let Some(core) = &self.core {
            if let Some(payload) = self.drafts.take_save() {
                core.save_state(&state_keys::drafts_save_key(), payload);
            }
            self.save_timer.cancel();
        }
    }

    /// Persist everything now and continue with `then` once it is durable
    /// (Flutter `await drafts.flush()`).
    pub(super) fn flush_then(&mut self, then: AfterFlush) {
        let Some(core) = self.core.clone() else {
            self.flush_failed(then, t("composer.errors.storageNotReady"));
            return;
        };
        if !self.drafts.is_loaded() {
            self.flush_failed(then, t("composer.errors.draftsLoading"));
            return;
        }
        let payload = self
            .drafts
            .take_save()
            .unwrap_or_else(|| self.full_payload());
        self.save_timer.cancel();
        let request = core.save_state_flushed(&state_keys::drafts_save_key(), payload);
        self.pending.insert(request, Pending::Flush { then });
    }

    fn full_payload(&mut self) -> Value {
        // take_save returned None: nothing changed since the last save; persist the same state
        // again so this flush has its own durability acknowledgement.
        self.drafts.mark_dirty();
        self.drafts.take_save().unwrap_or(Value::Null)
    }

    fn flush_failed(&mut self, then: AfterFlush, error: String) {
        let message = format!("Draft persistence failed: {error}");
        match then {
            AfterFlush::Send(job) => self.send_failed(
                job,
                &json!({"message": message, "outcomeUnknown": false, "local": true}),
            ),
            AfterFlush::Creation { draft_key } => self.creation_failed(
                &draft_key,
                &json!({"message": message, "outcomeUnknown": true}),
            ),
            AfterFlush::Nothing { panel } => {
                self.persist_error = Some(message);
                self.notify(
                    panel,
                    PanelNotice::CheckFinished {
                        key: String::new(),
                        message_id: String::new(),
                        error: self.persist_error.clone(),
                    },
                );
            }
        }
    }

    fn on_response(
        &mut self,
        cx: &mut Cx,
        host: &str,
        request_id: &str,
        pending: Pending,
        result: Result<Value, CoreError>,
    ) {
        let _ = cx;
        match pending {
            Pending::Flush { then } => match result {
                Ok(_) => {
                    self.persist_error = None;
                    match then {
                        AfterFlush::Send(job) => self.dispatch_send(job),
                        AfterFlush::Creation { draft_key } => self.creation_flushed(&draft_key),
                        AfterFlush::Nothing { .. } => {}
                    }
                }
                Err(error) => self.flush_failed(then, error.message),
            },
            Pending::Send { job } => self.send_result(job, result),
            Pending::Receipt {
                host,
                key,
                id,
                dismiss,
                panel,
            } => self.receipt_result(&host, &key, &id, dismiss, panel, result),
            Pending::ReceiptObservation { host } => {
                self.receipt_observation_result(&host, request_id, result)
            }
            Pending::TimelineObservation { host, key } => {
                self.timeline_observation_result(&host, &key, request_id, result)
            }
            Pending::DrainFetch { host, key } => self.drain_fetch_result(&host, &key, result),
            Pending::DrainChildren { host, key } => self.drain_children_result(&host, &key, result),
            Pending::Stop { .. } => {
                let error = match result {
                    Ok(payload) => psess_gui_core::response_error(&payload, "cancel_agent_request"),
                    Err(error) => Some(error),
                };
                if let Some(error) = error {
                    self.effects.push(UiEffect::Toast {
                        message: error.message,
                        is_error: true,
                    });
                }
                self.bump();
            }
            Pending::Creation { draft_key, step } => {
                self.creation_response(host, &draft_key, request_id, step, result)
            }
        }
        self.after_mutation();
    }

    pub(super) fn stopping(&self, host: &str, agent_id: &str) -> bool {
        self.pending.values().any(|request| {
            matches!(request, Pending::Stop { host: h, agent_id: a } if h == host && a == agent_id)
        })
    }

    pub(super) fn stop_generation(&self, host: &str, agent_id: &str) -> u64 {
        self.delivery
            .get(host)
            .and_then(|d| d.stops.get(agent_id))
            .copied()
            .unwrap_or_default()
    }

    /// The operator, not a stream terminal, owns this barrier. Stop is shared
    /// across panes and shortcuts, including the interval before the next draw.
    pub(super) fn request_stop(
        &mut self,
        core: &CoreHandle,
        host: &str,
        agent_id: &str,
        agent: &Value,
    ) {
        if self.stopping(host, agent_id) {
            return;
        }
        let request = self.stop_request(host, agent_id, agent);
        self.pause_delivery(host, agent_id);
        if !self.supports(host, "turnScopedStop") {
            self.effects.push(UiEffect::Toast {
                message: t("composer.cancel.updateHost"),
                is_error: true,
            });
            self.bump();
            return;
        }
        let id = core.request(host, request, "cancel_agent_response");
        self.pending.insert(
            id,
            Pending::Stop {
                host: host.to_owned(),
                agent_id: agent_id.to_owned(),
            },
        );
        self.bump();
    }

    fn stop_request(&self, host: &str, agent_id: &str, agent: &Value) -> Value {
        let mut request = json!({
            "type":"cancel_agent_request", "agentId":agent_id,
            "expectedTurnId":psess_protocol::helpers::stop_turn_id(agent)
        });
        // A flush can still be withdrawn locally. Only a dispatched, current
        // send may qualify a turn that hasn't reached the screen yet.
        for pending in self.pending.values() {
            if let Pending::Send { job } = pending
                && job.host == host
                && job.agent_id == agent_id
                && let Some(id) = job.message["messageId"].as_str()
                && self.active_send(&job.key) == Some(id)
            {
                request["expectedMessageId"] = json!(id);
                break;
            }
        }
        request
    }

    fn pause_delivery(&mut self, host: &str, agent_id: &str) {
        let delivery = self.delivery.entry(host.to_owned()).or_default();
        *delivery.stops.entry(agent_id.to_owned()).or_default() += 1;
        let mut unsent = Vec::new();
        for (id, request) in &mut self.pending {
            match request {
                Pending::Flush { then } if matches!(&*then, AfterFlush::Send(job) if job.host == host && job.agent_id == agent_id) =>
                {
                    // Keep observing the write, but strip its dispatch continuation.
                    if let AfterFlush::Send(job) =
                        std::mem::replace(then, AfterFlush::Nothing { panel: None })
                    {
                        unsent.push(job);
                    }
                }
                Pending::Send { job } if job.host == host && job.agent_id == agent_id => {
                    // An image may still be encoding. If the RPC already crossed
                    // the boundary, its receipt remains the delivery authority.
                    if let Some(core) = &self.core {
                        core.cancel_request(id);
                    }
                }
                _ => {}
            }
        }
        for job in unsent {
            let key = &job.key;
            let id = s(&job.message["messageId"]);
            if self.active_send(key) != Some(id) {
                continue;
            }
            self.active_sends.remove(key);
            let draft = &self.drafts.draft(key).fields;
            let previously_attempted = draft["receipts"][id].is_object();
            let mut queue = maps(&draft["queue"]);
            let mut fields = json!({});
            match job.origin {
                SendOrigin::Pending if self.drafts.owns_pending(key, &job.message) => {
                    let mut item = job.message;
                    if previously_attempted {
                        item["deliveryAttempted"] = json!(true);
                    }
                    hold_message(&mut item);
                    queue.insert(0, item);
                    fields["pending"] = Value::Null;
                }
                SendOrigin::Queue { .. } => {
                    if let Some(item) = queue.iter_mut().find(|item| item["messageId"] == id)
                        && item["state"] == "sending"
                    {
                        if !previously_attempted {
                            remove(item, "deliveryAttempted");
                        }
                        hold_message(item);
                    }
                }
                _ => continue,
            }
            fields["queue"] = Value::Array(queue);
            self.drafts.update(key, fields);
        }
        self.hold_queue(host, agent_id);
        self.after_mutation();
    }

    // ----- sends -----

    /// Persist the job's state, then send (Flutter: `await drafts.flush()` before the RPC).
    pub fn start_send(&mut self, job: SendJob) {
        // An idle read started before this submission is no longer authority
        // to release another prompt, even if it arrives after the receipt.
        self.invalidate_drain(&job.host, &job.key);
        self.active_sends.insert(
            job.key.clone(),
            s(get(&job.message, "messageId")).to_owned(),
        );
        self.remember_sent(&job.host, &job.agent_id, &job.message);
        self.bump();
        self.flush_then(AfterFlush::Send(job));
        self.after_mutation();
    }

    fn dispatch_send(&mut self, job: SendJob) {
        let Some(core) = self.core.clone() else {
            return;
        };
        // Dismissal or a receipt can settle this exact message during the
        // flush. A callback for that write must not dispatch it a second time.
        let id = &job.message["messageId"];
        let draft = &self.drafts.draft(&job.key).fields;
        let current = match job.origin {
            SendOrigin::Pending => draft["pending"]["messageId"] == *id,
            SendOrigin::Queue { .. } => list_ref(&draft["queue"])
                .iter()
                .any(|q| q["messageId"] == *id && q["state"] == "sending"),
        };
        if !current {
            self.finish_send(&job, None);
            return;
        }
        let fields = agent_message_fields(&job.agent_id, &job.message);
        let images = list(get(&job.message, "images"));
        let blob_dir = self.blobs.dir().to_path_buf();
        let request = core.operation(&job.host, move |client| {
            super::ops::rpc_with_images(
                client,
                "send_agent_message_request".into(),
                "send_agent_message_response".into(),
                fields,
                (!images.is_empty()).then_some(images),
                blob_dir,
                Some(psess_client::AGENT_PREPARATION_TIMEOUT),
            )
        });
        self.pending.insert(request, Pending::Send { job });
    }

    fn send_result(&mut self, job: SendJob, result: Result<Value, CoreError>) {
        let outcome = match result {
            Ok(envelope) => super::ops::open_envelope(&envelope),
            Err(error) => Err(
                json!({"code": error.code, "message": error.message, "outcomeUnknown": error.outcome_unknown}),
            ),
        };
        match outcome {
            Ok(payload) => self.send_succeeded(job, &payload),
            Err(error) => self.send_failed(job, &error),
        }
    }

    fn send_succeeded(&mut self, job: SendJob, payload: &Value) {
        let receipts = self.supports(&job.host, "agentMessageReceipts");
        let id = owned(get(&job.message, "messageId"));
        match job.origin {
            SendOrigin::Pending => {
                if receipts {
                    let receipt = get(payload, "receipt");
                    if non_empty_obj(receipt) {
                        self.drafts.apply_receipt(&job.key, receipt);
                    } else {
                        self.check_receipt(&job.host, &job.key, &id, false, job.panel);
                    }
                } else {
                    self.drafts.acknowledge(&job.key, &job.message);
                }
            }
            SendOrigin::Queue { .. } => {
                if receipts {
                    self.apply_receipt_everywhere(&job.host, get(payload, "receipt"));
                    let mut queue = maps(&self.drafts.draft(&job.key).fields["queue"]);
                    if let Some(entry) = queue.iter_mut().find(|q| s(get(q, "messageId")) == id)
                        && s(get(entry, "state")) == "sending"
                    {
                        set(entry, "state", json!("unacknowledged"));
                        self.drafts.update(&job.key, json!({"queue": queue}));
                    }
                } else {
                    let queue: Vec<Value> = maps(&self.drafts.draft(&job.key).fields["queue"])
                        .into_iter()
                        .filter(|q| s(get(q, "messageId")) != id)
                        .collect();
                    self.drafts.update(&job.key, json!({"queue": queue}));
                }
            }
        }
        self.finish_send(&job, None);
        self.notify(
            job.panel,
            PanelNotice::PromptSubmitted {
                agent_id: job.agent_id.clone(),
            },
        );
        if job.panel.is_none() {
            self.broadcast_prompt(&job.agent_id);
        }
    }

    pub(super) fn send_failed(&mut self, job: SendJob, error: &Value) {
        if let Some(receipt) = get(error, "details")
            .get("receipt")
            .filter(|r| non_empty_obj(r))
        {
            self.drafts.apply_receipt(&job.key, receipt);
        }
        let unknown = get(error, "outcomeUnknown") == &Value::Bool(true);
        let message = send_error_message(error);
        let id = owned(get(&job.message, "messageId"));
        let mut shown = None;
        match job.origin {
            SendOrigin::Pending => {
                // Persistence failures before the RPC are not definite rejections.
                let rejected = !unknown && get(error, "local") != &Value::Bool(true);
                if self
                    .drafts
                    .fail_send(&job.key, &job.message, &message, rejected)
                {
                    shown = Some(message.clone());
                }
            }
            SendOrigin::Queue { .. } => {
                let mut queue = maps(&self.drafts.draft(&job.key).fields["queue"]);
                if let Some(entry) = queue.iter_mut().find(|q| s(get(q, "messageId")) == id) {
                    let was_rejected = s(get(entry, "state")) == "rejected";
                    let state = if was_rejected || !unknown {
                        "rejected"
                    } else {
                        "unacknowledged"
                    };
                    let previous_error = get(entry, "error").clone();
                    set(entry, "state", json!(state));
                    set(
                        entry,
                        "error",
                        if was_rejected && !previous_error.is_null() {
                            previous_error
                        } else {
                            json!(message)
                        },
                    );
                    shown = Some(message.clone());
                }
                self.drafts.update(&job.key, json!({"queue": queue}));
            }
        }
        let drain = matches!(job.origin, SendOrigin::Queue { drain: true });
        self.finish_send(&job, if drain { None } else { shown });
    }

    fn finish_send(&mut self, job: &SendJob, error: Option<String>) {
        let id = owned(get(&job.message, "messageId"));
        if self.active_sends.get(&job.key) == Some(&id) {
            self.active_sends.remove(&job.key);
        }
        self.notify(
            job.panel,
            PanelNotice::SendFinished {
                key: job.key.clone(),
                message_id: id,
                error,
            },
        );
        self.bump();
        self.schedule(&job.host);
    }

    /// An automatic drain has no panel owner; every panel of that agent reacts.
    fn broadcast_prompt(&mut self, agent_id: &str) {
        for notices in self.notices.values_mut() {
            notices.push(PanelNotice::PromptSubmitted {
                agent_id: agent_id.to_owned(),
            });
        }
        self.bump();
    }

    pub(super) fn apply_receipt_everywhere(&mut self, host: &str, receipt: &Value) {
        if !non_empty_obj(receipt) {
            return;
        }
        let agent = s(get(receipt, "agentId"));
        for key in self.drafts.delivery_keys(host, Some(agent)) {
            self.drafts.apply_receipt(&key, receipt);
        }
    }

    // ----- blobs -----

    /// Store clipboard image bytes for `panel`; the result arrives as `ImagesStored`.
    pub fn store_image_bytes(&mut self, panel: u64, image: ClipboardImage) -> u64 {
        let token = self.blobs.next_token();
        self.blob_owners.insert(token, panel);
        self.blobs.submit(BlobJob::StoreBytes { token, image });
        token
    }

    pub fn import_images(&mut self, panel: u64, files: Vec<SelectedFile>) -> u64 {
        let token = self.blobs.next_token();
        self.blob_owners.insert(token, panel);
        self.blobs.submit(BlobJob::ImportImages { token, files });
        token
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn stat_paths(&mut self, panel: u64, paths: Vec<std::path::PathBuf>) -> u64 {
        let token = self.blobs.next_token();
        self.blob_owners.insert(token, panel);
        self.blobs.submit(BlobJob::Stat { token, paths });
        token
    }

    pub(crate) fn poll_save(&mut self) {
        if self.save_timer.due.is_some_and(|due| due <= Instant::now()) {
            self.save_pending();
        }
    }

    pub fn poll_background(&mut self, cx: &mut Cx) {
        self.poll_save();
        while let Some(result) = self.blobs.try_recv() {
            match result {
                // Composer pills/overlays redraw through the revision; other consumers
                // compare `texture_revision` after drawing a placeholder.
                BlobResult::Decoded { key, result } => {
                    self.blobs.install(cx, key, result);
                    self.texture_revision += 1;
                    self.bump();
                }
                // `notify` bumps the revision for the owning panel.
                BlobResult::Stored { token, images } => {
                    if let Some(panel) = self.blob_owners.remove(&token) {
                        self.notify(Some(panel), PanelNotice::ImagesStored { token, images });
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                BlobResult::Stat { token, files } => {
                    if let Some(panel) = self.blob_owners.remove(&token) {
                        self.notify(Some(panel), PanelNotice::FilesStat { token, files });
                    }
                }
            }
        }
    }

    /// Persist everything and report whether the store is healthy (shell quit path).
    pub fn flush_for_quit(&mut self, ui: &UiContext) -> Result<(), String> {
        if self.core.is_none() {
            self.core = Some(ui.core.clone());
        }
        self.save_pending();
        // In-flight sends are already durable (pending/queue state was flushed before the RPC),
        // so only a persistence failure keeps the window open (Flutter shell `drafts.flush()`).
        match self.persistence_error() {
            Some(error) => Err(format!("Draft persistence failed: {error}")),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod queue_recovery_tests {
    use super::*;
    use psess_gui_core::{CoreConfig, GuiCore};

    #[test]
    fn preview_cannot_grant_execution_or_expose_fork_context_to_another_host() {
        let mut svc = ComposerService::new();
        let message = json!({"initialPrompt":"내 질문","attachments":[
            {"type":"text","contextKind":"chat_history","title":"History","text":"private reply"}
        ]});
        svc.preview_new_session("a", "agent", StartingChat::from_message(&message));
        assert!(!svc.handoff_active("a", "agent"));
        assert!(svc.handoff_preview("b", "agent").is_none());
        let preview = svc.handoff_preview("a", "agent").unwrap();
        assert_eq!(preview.prompt, "내 질문");
        assert_eq!(preview.attachment, "History");
        svc.mark_sent("b", "agent", StartingChat::from_message(&message));
        svc.clear_handoff("a", "agent");
        assert!(svc.handoff_preview("a", "agent").is_none());
        assert!(svc.handoff_active("b", "agent"));
    }

    #[test]
    fn fork_persists_the_original_request_with_its_key_before_any_rpc() {
        use crate::features::composer::creation::{CreationStep, RunKind};
        use crate::features::composer::{ComposerKind, ComposerTarget};
        let dir = std::env::temp_dir().join(format!("psess-create-{}", uuid::Uuid::new_v4()));
        let core = GuiCore::start(
            CoreConfig {
                state_dir: dir.join("state"),
                daemon_home: Some(dir.join("daemon")),
                default_endpoint: None,
                tailnet_key_store: None,
            },
            Arc::new(|| {}),
        )
        .unwrap();
        let mut svc = ComposerService::new();
        svc.core = Some(core.handle());
        svc.drafts.load(&json!({}));
        let target = ComposerTarget {
            host_id: "host".into(),
            workspace_id: "workspace".into(),
            id: "fork".into(),
            kind: ComposerKind::Draft,
            ..Default::default()
        };
        let key = target.draft_key();
        let message = json!({"messageId":"first","text":"operator","attachments":[
            {"type":"text","title":"History","contextKind":"chat_history","text":"context"}
        ]});
        svc.drafts
            .update(&key, json!({"draft":true,"pending":message}));
        svc.start_creation(&target, &key, None, message, json!({"provider":"custom"}));
        let saved = svc.drafts.draft(&key).fields.clone();
        let frozen = &saved["creationRequest"];
        assert!(saved["creationKey"].is_string());
        assert_eq!(frozen["idempotencyKey"], saved["creationKey"]);
        assert_eq!(frozen["initialPrompt"], "operator");
        assert_eq!(frozen["clientMessageId"], "first");
        assert_eq!(frozen["attachments"][0]["contextKind"], "chat_history");
        assert!(
            !svc.pending
                .values()
                .any(|p| matches!(p, Pending::Creation { .. }))
        );
        svc.drafts.update(&key, json!({"text":"later edit"}));
        svc.creation_flushed(&key);
        assert!(svc.pending.values().any(|p| matches!(
            p,
            Pending::Creation {
                step: CreationStep::Submit(RunKind::Agent),
                ..
            }
        )));
        let after = svc.drafts.draft(&key);
        assert_eq!(after.fields["creationRequest"], *frozen);
        assert_eq!(after.text(), "later edit");
        drop(svc);
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recovered_draft_keeps_local_uncertainty_but_not_other_devices_history() {
        let mut service = ComposerService::new();
        let key = draft_key("host", "workspace", "agent");
        let receipt = |id: &str, revision: i64, phase: &str| json!({"agentId":"agent","messageId":id,"revision":revision,"phase":phase});
        service.drafts.load(&json!({"drafts":{(&key):{
            "text":"newer edit", "editorGeneration":8,
            "pending":{"messageId":"mine","text":"first","editorGeneration":7},
            "queue":[{"messageId":"second","state":"sending","text":"second"},
                     {"messageId":"next","state":"queued","sendNext":true,"text":"next"}],
            "receipts":{"ancient":receipt("ancient",2,"accepted"),"mine":receipt("mine",3,"dispatching")}
        }}}));
        let before = service.drafts.revision();
        for i in 0..512 {
            service
                .apply_receipt_everywhere("host", &receipt(&format!("other-{i}"), 1, "accepted"));
        }
        assert_eq!(service.drafts.revision(), before);
        let draft = service.drafts.draft(&key).fields.clone();
        assert_eq!(draft["receipts"].as_object().unwrap().len(), 1);
        assert_eq!(draft["queue"][0]["state"], "unacknowledged");
        assert_eq!(draft["queue"][1]["state"], "blocked");
        service.apply_receipt_everywhere("host", &receipt("mine", 2, "rejected"));
        assert_eq!(
            service.drafts.draft(&key).fields["pending"]["messageId"],
            "mine"
        );
        let job = SendJob {
            host: "host".into(),
            key: key.clone(),
            agent_id: "agent".into(),
            message: draft["queue"][0].clone(),
            origin: SendOrigin::Queue { drain: false },
            panel: None,
        };
        let error = psess_client::ClientError::new("DAEMON_RPC_ERROR", "lost outcome")
            .details(json!({"receipt":receipt("second",4,"outcome_unknown")}));
        let result = super::super::ops::envelope_error(error.into());
        service.send_result(job, Ok(result));
        let saved = service.drafts.take_save().unwrap();
        let mut recovered = DraftStore::default();
        recovered.load(&saved);
        assert_eq!(
            recovered.draft(&key).fields["queue"][0]["state"],
            "unacknowledged"
        );
        assert!(!receipt_can_retry(
            &recovered.draft(&key).fields["receipts"]["second"]
        ));
        assert!(recovered.apply_receipt(&key, &receipt("mine", 5, "accepted")));
        assert!(recovered.apply_receipt(&key, &receipt("second", 5, "accepted")));
        assert!(!recovered.apply_receipt(&key, &receipt("mine", 4, "rejected")));
        let draft = recovered.draft(&key);
        assert_eq!(draft.text(), "newer edit");
        let draft = &draft.fields;
        assert!(draft["pending"].is_null() && draft["failedMessage"].is_null());
        assert_eq!(draft["queue"][0]["messageId"], "next");
        assert!(draft["receipts"].as_object().is_none_or(|r| r.is_empty()));
    }

    #[test]
    fn sent_attachment_receipts_are_isolated_by_host() {
        let mut service = ComposerService::new();
        let message = |id| json!({"messageId": "same", "images": [{"blobId": id}]});
        service.remember_sent("host-a", "agent", &message("a"));
        service.remember_sent("host-b", "agent", &message("b"));
        service.remember_sent("host-a", "agent", &message("a-new"));
        assert_eq!(
            service.sent_lookup("host-a", "agent", "same").unwrap()["images"][0]["blobId"],
            "a-new"
        );
        assert_eq!(
            service.sent_lookup("host-b", "agent", "same").unwrap()["images"][0]["blobId"],
            "b"
        );
        assert!(service.sent_lookup("host-c", "agent", "same").is_none());
    }

    #[test]
    fn model_recovery_holds_unsent_prompts_for_explicit_delivery() {
        let mut service = ComposerService::new();
        let key = draft_key("host", "workspace", "agent");
        let other = draft_key("host", "workspace", "other");
        let other_host = draft_key("other-host", "workspace", "agent");
        let first = json!({"state":"queued","messageId":"first","text":"first prompt"});
        let second = json!({"state":"queued","messageId":"second","text":"second prompt"});
        let uncertain = json!({"state":"unacknowledged","messageId":"uncertain"});
        service.drafts.load(&json!({"drafts": {
            (&key): {"text":"draft", "queue":[first, uncertain, second]},
            (&other): {"queue":[first]},
            (&other_host): {"queue":[first]}
        }}));

        service.hold_queue("host", "agent");
        // A readiness check already in flight still cannot auto-drain.
        service.drain_fetch_result("host", &key, Ok(json!({"agent":{"status":"idle"}})));
        let draft = service.drafts.draft(&key);
        assert_eq!(draft.text(), "draft");
        let draft = &draft.fields;
        assert_eq!(draft["queue"][1], uncertain);
        for (index, original) in [(0, &first), (2, &second)] {
            assert_eq!(draft["queue"][index]["state"], "blocked");
            assert_eq!(draft["queue"][index]["text"], original["text"]);
        }
        assert_eq!(service.drafts.draft(&other).fields["queue"][0], first);
        assert_eq!(service.drafts.draft(&other_host).fields["queue"][0], first);
    }

    #[test]
    fn stop_targets_the_displayed_turn_and_only_the_current_local_send() {
        let mut service = ComposerService::new();
        let key = draft_key("host", "workspace", "agent");
        let agent = json!({"activeTurn":{"turnId":"b"},"lastTurnId":"a"});
        let job = SendJob {
            host: "host".into(),
            key: key.clone(),
            agent_id: "agent".into(),
            message: json!({"messageId":"outgoing"}),
            origin: SendOrigin::Pending,
            panel: None,
        };
        service.pending.insert("rpc".into(), Pending::Send { job });
        service.active_sends.insert(key.clone(), "outgoing".into());
        let request = service.stop_request("host", "agent", &agent);
        assert_eq!(request["expectedTurnId"], "b");
        assert_eq!(request["expectedMessageId"], "outgoing");
        for (host, id) in [("other", "agent"), ("host", "other")] {
            assert!(
                service
                    .stop_request(host, id, &agent)
                    .get("expectedMessageId")
                    .is_none()
            );
        }
        service.active_sends.remove(&key);
        let idle = service.stop_request("host", "agent", &json!({"lastTurnId":"b"}));
        assert_eq!(idle["expectedTurnId"], "b");
        assert!(idle.get("expectedMessageId").is_none());
        let empty = service.stop_request("host", "agent", &Value::Null);
        assert_eq!(empty.get("expectedTurnId"), Some(&Value::Null));
    }

    #[test]
    fn interjection_stop_withdraws_unflushed_work_and_holds_only_this_agents_queue() {
        let mut service = ComposerService::new();
        let key = draft_key("host", "workspace", "parent");
        let other = draft_key("other", "workspace", "parent");
        let pending =
            json!({"messageId":"now","text":"change direction","activeTurnBehavior":"steer"});
        let later = json!({"messageId":"later","text":"afterwards","state":"queued"});
        let uncertain = json!({"messageId":"attempted","state":"unacknowledged"});
        service.drafts.load(&json!({"drafts": {
            (&key): {"text":"still editing","pending":pending,"queue":[later, uncertain]},
            (&other): {"queue":[later]}
        }}));
        service.active_sends.insert(key.clone(), "now".into());
        service.pending.insert(
            "write".into(),
            Pending::Flush {
                then: AfterFlush::Send(SendJob {
                    host: "host".into(),
                    key: key.clone(),
                    agent_id: "parent".into(),
                    message: pending,
                    origin: SendOrigin::Pending,
                    panel: None,
                }),
            },
        );
        service.pause_delivery("host", "parent");
        // Neither a stale idle probe nor a late successful disk write can send it.
        service.drain_fetch_result("host", &key, Ok(json!({"agent":{"status":"idle"}})));
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let write = service.pending.remove("write").unwrap();
        service.on_response(&mut cx, "host", "write", write, Ok(json!({})));
        assert!(!service.is_sending(&key));
        let draft = service.drafts.draft(&key);
        assert_eq!(draft.text(), "still editing");
        let draft = &draft.fields;
        assert!(draft["pending"].is_null());
        assert_eq!(draft["queue"][0]["text"], "change direction");
        assert_eq!(draft["queue"][0]["state"], "blocked");
        assert_eq!(draft["queue"][1]["messageId"], "later");
        assert_eq!(draft["queue"][1]["state"], "blocked");
        assert_eq!(draft["queue"][2], uncertain);
        assert_eq!(service.drafts.draft(&other).fields["queue"][0], later);
    }

    #[test]
    fn interjection_burst_preserves_behavior_and_admission_order_ahead_of_future_prompts() {
        use crate::features::composer::controller::Controller;

        let dir = std::env::temp_dir().join(format!("psess-steer-{}", uuid::Uuid::new_v4()));
        let core = GuiCore::start(
            CoreConfig {
                state_dir: dir.join("state"),
                daemon_home: Some(dir.join("daemon")),
                default_endpoint: None,
                tailnet_key_store: None,
            },
            Arc::new(|| {}),
        )
        .unwrap();
        let mut ui = UiContext::new(core.handle());
        let mut service = ComposerService::new();
        service.core = Some(core.handle());
        service.hosts.insert(
            "host".into(),
            HostState {
                connected: true,
                server_info: json!({"features":{"agentMessageReceipts":true}}),
                ..Default::default()
            },
        );
        service.drafts.load(&json!({}));
        let previous = SERVICE.with(|slot| slot.replace(Some(service)));
        let mut ctl = Controller::new(1);
        ctl.target.host_id = "host".into();
        ctl.target.workspace_id = "ws".into();
        ctl.target.id = "agent".into();
        ctl.key = ctl.target.draft_key();
        ctl.initialized = true;
        ctl.agent.execution_authorized = true;
        ctl.agent.running = true;
        for (text, mode) in [
            ("first", "steer"),
            ("later", "queue"),
            ("second", "interrupt"),
            ("third", "steer"),
        ] {
            ctl.editor_changed(text.into(), text.len(), None);
            ctl.submit(&mut ui, None, Some(mode));
        }
        // A duplicate click does not re-submit the previous editor generation.
        ctl.submit(&mut ui, None, None);
        let mut service = SERVICE.with(|slot| slot.replace(previous).unwrap());
        let key = &ctl.key;
        let draft = &service.drafts.draft(key).fields;
        assert_eq!(draft["pending"]["text"], "first");
        assert_eq!(draft["pending"]["activeTurnBehavior"], "steer");
        assert_eq!(draft["queue"].as_array().unwrap().len(), 3);
        assert_eq!(draft["queue"][0]["text"], "second");
        assert_eq!(draft["queue"][1]["text"], "third");
        assert_eq!(draft["queue"][2]["text"], "later");
        let first = draft["pending"]["messageId"].clone();
        let second = draft["queue"][0]["messageId"].clone();
        let acknowledge = |service: &mut ComposerService, id: &Value| {
            let request = service
                .pending
                .iter()
                .find_map(|(req, pending)| {
                    matches!(pending, Pending::Flush { then: AfterFlush::Send(job) }
                    if job.message["messageId"] == *id)
                    .then(|| req.clone())
                })
                .unwrap();
            let Pending::Flush {
                then: AfterFlush::Send(job),
            } = service.pending.remove(&request).unwrap()
            else {
                unreachable!()
            };
            service.send_succeeded(
                job,
                &json!({"receipt": {
                    "agentId":"agent","messageId":id,"revision":1,"phase":"accepted"
                }}),
            );
        };
        acknowledge(&mut service, &first);
        let draft = &service.drafts.draft(key).fields;
        assert_eq!(draft["queue"][0]["state"], "sending");
        assert_eq!(draft["queue"][0]["activeTurnBehavior"], "interrupt");
        assert_eq!(draft["queue"][1]["state"], "queued");
        acknowledge(&mut service, &second);
        let draft = &service.drafts.draft(key).fields;
        assert_eq!(draft["queue"][0]["text"], "third");
        assert_eq!(draft["queue"][0]["activeTurnBehavior"], "steer");
        assert_eq!(draft["queue"][0]["state"], "sending");
        assert_eq!(draft["queue"][1]["state"], "queued");
        service.pause_delivery("host", "agent");
        let draft = &service.drafts.draft(key).fields;
        assert_eq!(draft["queue"][0]["state"], "blocked");
        assert_eq!(draft["queue"][1]["state"], "blocked");
        drop(service);
        drop(ui);
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn overflow_wakes_pending_delivery_on_the_same_connection() {
        let dir = std::env::temp_dir().join(format!("psess-delivery-{}", uuid::Uuid::new_v4()));
        let core = GuiCore::start(
            CoreConfig {
                state_dir: dir.join("state"),
                daemon_home: Some(dir.join("daemon")),
                default_endpoint: None,
                tailnet_key_store: None,
            },
            Arc::new(|| {}),
        )
        .unwrap();
        let mut service = ComposerService::new();
        service.collected = true; // Do not run file maintenance for this fixture.
        service.hosts.insert(
            "host".into(),
            HostState {
                connected: true,
                generation: 7,
                ..HostState::default()
            },
        );
        let key = draft_key("host", "workspace", "agent");
        service.drafts.load(&json!({"drafts": {
            (&key): {"queue": [{"state": "queued", "messageId": "held"}]}
        }}));
        let _ = service.drafts.drain_delivery_changed();
        let mut ui = UiContext::new(core.handle());
        let mut cx = Cx::new(Box::new(|_, _| {}));
        service.handle_core_events(&mut cx, &mut ui);
        assert!(service.pending.is_empty());

        ui.events.push(CoreEvent::HostResync {
            host_id: "host".into(),
        });
        service.handle_core_events(&mut cx, &mut ui);
        service.handle_core_events(&mut cx, &mut ui);
        assert_eq!(service.hosts["host"].generation, 7);
        assert!(service.connected("host"));
        assert_eq!(service.pending.len(), 1);
        assert!(matches!(
            service.pending.values().next(),
            Some(Pending::TimelineObservation { host, key: observed })
                if host == "host" && observed == &key
        ));
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod draft_save_tests {
    use super::*;

    #[test]
    fn ordinary_edits_coalesce_until_quiet_or_two_second_cap() {
        let mut drafts = DraftStore::default();
        drafts.load(&json!({}));
        let mut timer = DraftSaveTimer::new();
        let start = Instant::now();
        let key = draft_key("host", "workspace", "agent");
        for edit in 0..100 {
            drafts.edit_text(&key, format!("edit {edit}").into());
            timer.schedule(drafts.revision(), start + Duration::from_millis(edit * 20));
            assert!(!drafts.flushed());
        }
        assert_eq!(timer.due, Some(start + Duration::from_secs(2)));
        let payload = drafts.take_save().unwrap();
        assert_eq!(payload["drafts"][&key]["text"], "edit 99");
        assert!(drafts.take_save().is_none());
        timer.cancel();
        drafts.edit_text(&key, "last edit".into());
        timer.schedule(drafts.revision(), start + Duration::from_secs(3));
        assert_eq!(timer.due, Some(start + Duration::from_millis(3500)));
        assert_eq!(
            drafts.take_save().unwrap()["drafts"][&key]["text"],
            "last edit"
        );
    }
}

/// submit.ts: the error's own message, else composer.errors.failedToSend.
pub fn send_error_message(error: &Value) -> String {
    let message = s(get(error, "message")).trim().to_owned();
    if message.is_empty() {
        t("composer.errors.failedToSend")
    } else {
        message
    }
}

#[cfg(test)]
mod provider_request_tests {
    use super::ProviderRequests;

    #[test]
    fn filesystem_root_does_not_join_the_default_directory_catalog() {
        let mut requests = ProviderRequests::default();
        requests.request("host", "", || "home".into());
        assert_eq!(requests.request("host", "/", || "root".into()), "root");
    }

    #[test]
    fn concurrent_consumers_share_one_response_id_per_scope() {
        let mut requests = ProviderRequests::default();
        let mut sends = 0;
        for _ in 0..20 {
            let id = requests.request("host", " /workspace/ ", || {
                sends += 1;
                "shared".into()
            });
            assert_eq!(id, "shared");
        }
        assert_eq!(sends, 1);
        assert_eq!(
            requests.request("host", "/workspace", || panic!("already in flight")),
            "shared"
        );
        assert_eq!(
            requests.request("other-host", "/workspace", || "other-host".into()),
            "other-host"
        );
        assert_eq!(
            requests.request("host", "/other", || "other-cwd".into()),
            "other-cwd"
        );
    }

    #[test]
    fn completion_releases_only_its_request_for_success_or_failure() {
        let mut requests = ProviderRequests::default();
        requests.request("host", "/workspace", || "first".into());
        requests.request("host", "/other", || "other".into());
        requests.finish("host", "unrelated");
        assert_eq!(
            requests.request("host", "/workspace", || panic!("still in flight")),
            "first"
        );
        // The service invokes finish before inspecting either Ok or Err.
        for next in ["after-success", "after-failure"] {
            let previous = requests.request("host", "/workspace", || panic!("still in flight"));
            requests.finish("host", &previous);
            assert_eq!(requests.request("host", "/workspace", || next.into()), next);
            assert_eq!(
                requests.request("host", "/other", || panic!("unrelated scope")),
                "other"
            );
        }
    }

    #[test]
    fn reconnect_releases_ownership_without_old_response_releasing_replacement() {
        let mut requests = ProviderRequests::default();
        requests.request("host", "/workspace", || "old".into());
        requests.request("other-host", "/workspace", || "other".into());
        requests.reset("host");
        assert_eq!(
            requests.request("host", "/workspace", || "new".into()),
            "new"
        );
        requests.finish("host", "old");
        assert_eq!(
            requests.request("host", "/workspace", || panic!("replacement in flight")),
            "new"
        );
        assert_eq!(
            requests.request("other-host", "/workspace", || panic!("unrelated host")),
            "other"
        );
    }
}
