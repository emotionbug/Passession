//! One viewed conversation (port of `chat_controller.dart` ChatController):
//! subscription membership, authoritative catch-up (viewed-timeline-sync.ts),
//! response reconciliation (session-stream-reducers.ts processTimelineResponse)
//! and live stream sequencing (processAgentStreamEvent).
//!
//! The Dart controller is async; here every await point is an explicit state
//! (`Pending` request routes, `LoadOp` queue, retry `Timer`s). Request
//! responses arrive through `TimelineStore`, which owns the routing table.

use super::fold::{TimelineFold, TimelineShape};
use super::json::*;
use crate::common::{FileLinkIntent, UiEffect};
use makepad_widgets::{Cx, Timer};
use psess_gui_core::{CoreError, CoreHandle, RequestId};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// timeline-fetch-policy.ts TIMELINE_FETCH_PAGE_SIZE: projected items per page.
pub const TIMELINE_FETCH_PAGE_SIZE: i64 = 40;
const CHILD_PAGE_SIZE: i64 = 20;

/// The most rows one `before` page asks for while paging back to a row to reveal
/// (chat find, a prompt jump). Large pages limit network round trips for a
/// target thousands of rows back.
const REVEAL_PAGE_SIZE: i64 = 400;

/// Projected entries a conversation keeps once its history is cut back. Rows a
/// running agent appends would otherwise accumulate for as long as the tab stays
/// open, and every update and frame walks all of them.
pub const RETAINED_ENTRIES: usize = 200;
/// The projection length at which history is cut back to [RETAINED_ENTRIES]:
/// twice as long, so one cut pays for the next [RETAINED_ENTRIES] appended entries.
const TRIM_ENTRIES: usize = 2 * RETAINED_ENTRIES;

/// viewed-timeline-sync.ts getNextRetryDelayMs: 1s doubling to a 30s ceiling.
pub fn next_retry_delay(previous: Option<f64>) -> f64 {
    match previous {
        None => 1.0,
        Some(previous) => (previous * 2.0).min(30.0),
    }
}

const HIDDEN_SUBSCRIPTION_GRACE: f64 = 30.0;
const BACKGROUND_SUBSCRIPTION_GRACE: f64 = 2.0;

/// A slow history request can span many GUI batches. Beyond this many buffered
/// events, recover positioned rows from the checkpoint instead of copying them.
const LIVE_BUFFER_LIMIT: usize = 256;

#[derive(Debug, PartialEq, Eq)]
enum VisibilityChange {
    None,
    Grace,
    Resume,
}

/// Visibility is aggregated across every view before reaching this policy.
struct SubscriptionVisibility {
    visible: bool,
    suspended: bool,
}

impl SubscriptionVisibility {
    fn new() -> Self {
        Self {
            visible: false,
            suspended: true,
        }
    }

    fn update(&mut self, visible: bool) -> VisibilityChange {
        if self.visible == visible {
            return VisibilityChange::None;
        }
        self.visible = visible;
        if visible {
            if std::mem::replace(&mut self.suspended, false) {
                VisibilityChange::Resume
            } else {
                VisibilityChange::None
            }
        } else if !self.suspended {
            VisibilityChange::Grace
        } else {
            VisibilityChange::None
        }
    }

    fn expire(&mut self) -> bool {
        if self.visible || self.suspended {
            return false;
        }
        self.suspended = true;
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub host_id: String,
    /// The real agent (the parent for a provider subagent pane).
    pub agent_id: String,
    pub subagent_id: Option<String>,
}

impl SessionKey {
    pub fn is_subagent(&self) -> bool {
        self.subagent_id.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncStatus {
    Ready,
    Pending,
    Error,
    Retrying,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionStatus {
    Ready,
    Preparing,
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cursor {
    pub epoch: String,
    pub seq: i64,
}

impl Cursor {
    fn to_json(&self) -> Value {
        json!({"epoch": self.epoch, "seq": self.seq})
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CatchUp {
    Running,
    Complete,
    Error,
    /// A missing transcript needs an explicit retry or a new host connection.
    Unavailable,
}

/// Authority observed during this membership, independent of the displayed
/// agent. A turn event can update that display without supplying a snapshot.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SnapshotSource {
    Unknown,
    Persisted,
    Live,
}

#[derive(PartialEq, Eq)]
enum PageOutcome {
    Accepted,
    NeedsTail,
}

fn omp_history_unavailable(message: &str) -> bool {
    if message.starts_with("OMP_HISTORY_UNAVAILABLE:") {
        return true;
    }
    // COMPAT(ompHistoryUnavailable): added in v0.13.67, remove after 2027-06-13 once hosts mark missing transcripts.
    message.starts_with("JSONL process exited:")
        && message.lines().any(|line| {
            line.split_once("Session ")
                .is_some_and(|(_, detail)| detail.contains(" not found"))
        })
}

pub(super) fn unavailable_history_message() -> String {
    super::i18n::t("agentPanel.states.ompHistoryUnavailable")
}

/// agent-snapshots.ts derivePendingPermissionKey, scoped to one agent.
pub fn pending_permission_key(request: &Value) -> String {
    let metadata = get(request, "metadata");
    for candidate in [
        get(request, "id"),
        get(metadata, "id"),
        get(request, "name"),
        get(request, "title"),
    ] {
        if let Some(s) = non_empty_str(candidate) {
            return s.to_owned();
        }
    }
    let input = if !get(request, "input").is_null() {
        get(request, "input").clone()
    } else if !get(request, "metadata").is_null() {
        get(request, "metadata").clone()
    } else {
        json!({})
    };
    let kind = match get(request, "kind") {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    };
    format!(
        "{kind}:{}",
        serde_json::to_string(&input).unwrap_or_default()
    )
}

/// What a session asked the host for; the store routes the response back.
#[derive(Clone, Debug)]
pub enum Pending {
    Membership {
        generation: u64,
    },
    Fetch {
        direction: &'static str,
        force_replace: bool,
        generation: u64,
    },
    Subagents,
    /// The transcript is shared; action results belong to the initiating panel.
    Action {
        kind: ActionKind,
        replies: Weak<RefCell<Vec<Completion>>>,
        owner: Option<makepad_widgets::TimerOwner>,
    },
}

/// Mutations whose result a view reacts to.
#[derive(Clone, Debug, PartialEq)]
pub enum ActionKind {
    Permission {
        key: String,
    },
    Rename,
    Refresh,
    Unarchive,
    Archive,
    Delete,
    Detach,
    Fork,
    Rewind {
        mode: String,
        text: String,
    },
    ListPrompts {
        request: u64,
    },
    OutlineMenu,
    Search {
        token: u64,
    },
    ToolDetail {
        token: u64,
    },
    ClearAttention,
    ArchiveSubagent {
        key: String,
    },
    DetachSubagent {
        host_id: String,
        agent_id: String,
    },
    /// "Delete finished subagents": one managed child (`delete_agent_request`).
    DeleteFinished {
        key: String,
    },
    /// "Delete finished subagents": this agent's finished provider children.
    DeleteProviderSubagents {
        ids: Vec<String>,
    },
    StopProviderTask {
        token: String,
    },
    RerunProviderJob,
    AcknowledgeProviderJob,
    /// A question asked beside the turn (OMP `/btw`).
    SideQuestion {
        message_id: uuid::Uuid,
    },
    SideQuestionStop,
    LookupFile {
        token: String,
        target: super::links::InlinePathTarget,
        intent: FileLinkIntent,
    },
    ProbeFolder {
        generation: u64,
        target: super::links::InlinePathTarget,
        intent: FileLinkIntent,
    },
}

#[derive(Clone, Debug)]
pub struct Completion {
    pub kind: ActionKind,
    pub result: Result<Value, CoreError>,
}

#[derive(Clone, Debug)]
enum LoadOp {
    CatchUp { generation: u64, gap: bool },
    Tail { force_replace: bool },
    Older { reveal: Option<Reveal> },
}

#[derive(Clone, Debug)]
struct ActiveLoad {
    op: LoadOp,
    request: Option<RequestId>,
    /// CatchUp: the first resume is bounded (install the latest tail instead
    /// of replaying every page).
    fallback_to_latest_tail: bool,
    forced_tail: bool,
    /// Older/reveal: the start cursor before the page, to detect no progress.
    previous_start: Option<i64>,
}

/// Dropping a find or outline jump stops its older-page chain. A page
/// already on the wire still belongs to the shared transcript.
#[derive(Clone, Debug)]
struct Reveal {
    seq: i64,
    result: Weak<Cell<Option<bool>>>,
}

impl Reveal {
    fn finish(self, ok: bool) {
        if let Some(result) = self.result.upgrade() {
            result.set(Some(ok));
        }
    }
}

/// Where a host response goes back to.
#[derive(Clone, Debug)]
pub struct RequestRoute {
    pub key: SessionKey,
    pub pending: Pending,
    pub request_type: String,
}

/// Everything a session needs to talk to the host for one call.
pub struct Io<'a> {
    pub cx: &'a mut Cx,
    pub core: &'a CoreHandle,
    pub server_info: &'a Value,
    pub requests: &'a mut HashMap<RequestId, RequestRoute>,
    pub(super) timer_sessions: &'a mut HashMap<u64, SessionKey>,
    pub(super) replies: Weak<RefCell<Vec<Completion>>>,
    pub effects: &'a mut Vec<UiEffect>,
    pub create_handoff: bool,
}

impl Io<'_> {
    fn pending_action(&self, kind: ActionKind) -> Pending {
        Pending::Action {
            kind,
            replies: self.replies.clone(),
            owner: self.cx.timer_owner(),
        }
    }

    pub fn supports(&self, feature_name: &str) -> bool {
        feature(self.server_info, feature_name)
    }

    fn start_timeout(&mut self, key: &SessionKey, delay: f64) -> Timer {
        let timer = self
            .cx
            .with_timer_owner(crate::common::TIMELINE_TIMERS, |cx| cx.start_timeout(delay));
        self.timer_sessions.insert(timer.0, key.clone());
        timer
    }

    fn stop_timer(&mut self, timer: Timer) {
        if !timer.is_empty() {
            self.timer_sessions.remove(&timer.0);
            self.cx.stop_timer(timer);
        }
    }
}

/// Live descriptor changes received after a list request take precedence
/// over that list, including removals whose descriptor no longer exists.
struct SubagentLoad {
    request: RequestId,
    changed: HashSet<String>,
}

pub struct ChatSession {
    pub key: SessionKey,
    // Most projected rows are already display-ready. Share them with the
    // fold until an update combines chunks or changes the displayed item.
    rows: VecDeque<Rc<Value>>,
    /// Adjacent older pages waiting to join the retained fold at publication.
    prepended: usize,
    fold: TimelineFold,
    projection_pending: bool,
    /// The projection (fold entries); a new Rc only when an entry changed.
    pub timeline: Rc<Vec<Rc<Value>>>,
    pub(super) timeline_shape: Rc<TimelineShape>,
    /// The newest task list (`todo`) entry the conversation showed, also after
    /// its row left the retained history.
    pub tasks: Option<Rc<Value>>,
    /// A view shows history older than the newest rows (or something that
    /// refers to one of them): nothing is cut back meanwhile.
    history_held: bool,
    /// The projection length at which the next cut is attempted.
    trim_at: usize,
    /// Text-only frames share these inputs with every displaying panel.
    pub agent: Arc<Value>,
    /// Directory updates carry counts, not necessarily the retained output.
    pub job_history: Rc<Vec<Value>>,
    /// Pending permission requests by [pending_permission_key], in arrival order.
    pub permissions: Rc<Vec<(String, Value)>>,
    pub subagents: Rc<Vec<Value>>,
    subagent_load: Option<SubagentLoad>,
    /// Turn starts by turn id; shared with every presented snapshot.
    pub turns: Rc<HashMap<String, Value>>,
    pub epoch: Option<String>,
    pub start_cursor: Option<Cursor>,
    pub end_cursor: Option<Cursor>,
    pub has_older: bool,
    /// An intermediate catch-up page is not the end of the visible turn.
    pub has_newer: bool,
    pub loading: bool,
    pub connected: bool,
    /// Authoritative history has been applied (session-store status "synced").
    pub synced: bool,
    /// The catch-up or subscription failure the sync-error callout reports.
    pub error: Option<String>,
    pub notice: Option<String>,
    /// The latest parent page came from the host's saved checkpoint.
    pub history_saved: bool,
    preparation_retry: bool,
    live_refresh_done: bool,
    snapshot_source: SnapshotSource,
    refresh_pending: bool,
    child_refresh: Value,
    generation: u64,
    buffer: Vec<Value>,
    queue: VecDeque<LoadOp>,
    active: Option<ActiveLoad>,

    // Membership (viewed-timeline-sync.ts reconcileMembership).
    subscribed: bool,
    membership_needs_retry: bool,
    membership_generation: u64,
    /// The core observation that owns this chat's timeline membership.
    observation: Option<RequestId>,
    membership_retry: Timer,
    membership_delay: Option<f64>,

    // Catch-up.
    catch_up: Option<CatchUp>,
    catch_up_generation: u64,
    gap_pending: bool,
    catch_up_retry: Timer,
    catch_up_delay: Option<f64>,

    pending: bool,
    manual_retry: bool,
    visibility: SubscriptionVisibility,
    hidden_timer: Timer,
    disposed: bool,

    /// Failed older-history pages (each owns a transient toast).
    pub older_failures: u32,
    /// Bumps on every observable change; views redraw when it moves.
    pub version: u64,
    /// The first catch-up failed before any history landed.
    pub initial_sync_failed: bool,
    pub hydrated: bool,
    pub ended_create_handoff: bool,
}

impl ChatSession {
    pub fn new(key: SessionKey, connected: bool) -> Self {
        Self {
            key,
            rows: VecDeque::new(),
            prepended: 0,
            fold: TimelineFold::default(),
            projection_pending: false,
            timeline: Rc::new(Vec::new()),
            timeline_shape: Rc::default(),
            tasks: None,
            history_held: false,
            trim_at: TRIM_ENTRIES,
            agent: Arc::new(Value::Object(Default::default())),
            job_history: Rc::default(),
            permissions: Rc::default(),
            subagents: Rc::default(),
            subagent_load: None,
            turns: Rc::new(HashMap::new()),
            epoch: None,
            start_cursor: None,
            end_cursor: None,
            has_older: false,
            has_newer: false,
            loading: false,
            connected,
            synced: false,
            error: None,
            notice: None,
            history_saved: false,
            preparation_retry: false,
            live_refresh_done: false,
            snapshot_source: SnapshotSource::Unknown,
            refresh_pending: false,
            child_refresh: Value::Null,
            generation: 0,
            buffer: Vec::new(),
            queue: VecDeque::new(),
            active: None,
            subscribed: false,
            membership_needs_retry: false,
            membership_generation: 0,
            observation: None,
            membership_retry: Timer::empty(),
            membership_delay: None,
            catch_up: None,
            catch_up_generation: 0,
            gap_pending: false,
            catch_up_retry: Timer::empty(),
            catch_up_delay: None,
            pending: true,
            manual_retry: false,
            visibility: SubscriptionVisibility::new(),
            hidden_timer: Timer::empty(),
            disposed: false,
            older_failures: 0,
            version: 1,
            initial_sync_failed: false,
            hydrated: false,
            ended_create_handoff: false,
        }
    }

    fn notify(&mut self) {
        self.version = self.version.wrapping_add(1);
        // use-agent-screen-state-machine.ts updateInitialSyncFailureMemory.
        if self.synced {
            self.hydrated = true;
            self.initial_sync_failed = false;
        } else if self.sync_status() == SyncStatus::Error && self.error.is_some() {
            self.initial_sync_failed = true;
        }
    }

    pub fn is_subagent(&self) -> bool {
        self.key.is_subagent()
    }

    pub fn agent_id(&self) -> &str {
        &self.key.agent_id
    }

    /// Execution readiness from the agent snapshot's `preparation`.
    pub fn execution(&self) -> ExecutionStatus {
        let preparation = get(&self.agent, "preparation");
        if !preparation.is_object() {
            return ExecutionStatus::Ready;
        }
        if get(preparation, "status") == "failed" {
            ExecutionStatus::Failed
        } else {
            ExecutionStatus::Preparing
        }
    }

    fn preparation_failure(&self) -> Option<&str> {
        (self.execution() == ExecutionStatus::Failed)
            .then(|| str_of(get(get(&self.agent, "preparation"), "error")))
    }

    pub fn preparation_error(&self) -> Option<String> {
        self.preparation_failure().map(str::to_owned)
    }

    pub(super) fn history_unavailable(&self) -> bool {
        self.catch_up == Some(CatchUp::Unavailable)
            || self.error.as_deref().is_some_and(omp_history_unavailable)
    }

    pub(super) fn preparation_unavailable(&self) -> bool {
        self.preparation_failure()
            .is_some_and(omp_history_unavailable)
    }

    pub fn preparation_retrying(&self) -> bool {
        self.preparation_retry
    }

    pub fn running(&self, create_handoff: bool) -> bool {
        // A provider child's timeline shares the parent's agent updates,
        // but not its execution lifetime.
        if let Some(id) = self.key.subagent_id.as_deref() {
            return self
                .subagents
                .iter()
                .any(|child| child["id"] == id && child["status"] == "running");
        }
        self.execution() == ExecutionStatus::Ready
            && ((self.agent["snapshotAvailability"] != "last_persisted"
                && (self.agent["status"] == "running" || !self.agent["activeTurn"].is_null()))
                || (create_handoff
                    && self.snapshot_source != SnapshotSource::Live
                    && (map(&self.agent).is_empty() || self.agent["status"] == "idle")))
    }

    /// Sends, send-now and agent controls need a live snapshot.
    pub fn execution_authorized(&self, create_handoff: bool) -> bool {
        self.connected
            && self.catch_up != Some(CatchUp::Unavailable)
            && self.execution() == ExecutionStatus::Ready
            && (self.snapshot_source == SnapshotSource::Live || create_handoff)
    }

    pub fn child_refreshing(&self) -> bool {
        self.is_subagent() && get(&self.child_refresh, "status") == "refreshing"
    }

    pub fn child_refresh_error(&self) -> Option<String> {
        (self.is_subagent() && get(&self.child_refresh, "status") == "failed")
            .then(|| str_of(get(&self.child_refresh, "error")).to_owned())
    }

    /// viewed-timeline-sync.ts getAgentTimelineStatus.
    pub fn sync_status(&self) -> SyncStatus {
        if self.manual_retry {
            SyncStatus::Retrying
        } else if self.error.is_some() {
            SyncStatus::Error
        } else if self.pending {
            SyncStatus::Pending
        } else {
            SyncStatus::Ready
        }
    }

    pub fn archived(&self) -> bool {
        !get(&self.agent, "archivedAt").is_null()
    }

    // ── host plumbing ───────────────────────────────────────────────────

    fn send(
        &mut self,
        io: &mut Io,
        pending: Pending,
        ty: &str,
        response: &str,
        mut fields: Value,
    ) -> RequestId {
        if let Some(obj) = fields.as_object_mut() {
            obj.insert("type".into(), Value::String(ty.to_owned()));
        }
        let id = io.core.request(&self.key.host_id, fields, response);
        io.requests.insert(
            id.clone(),
            RequestRoute {
                key: self.key.clone(),
                pending,
                request_type: ty.to_owned(),
            },
        );
        id
    }

    /// Agent-scoped action; its notice becomes a toast.
    pub fn action(
        &mut self,
        io: &mut Io,
        kind: ActionKind,
        ty: &str,
        response: &str,
        fields: Value,
    ) -> RequestId {
        let mut body = fields;
        body["agentId"] = Value::String(self.key.agent_id.clone());
        let pending = io.pending_action(kind);
        self.send(io, pending, ty, response, body)
    }

    /// Requests not scoped to this agent (subagent archive/detach, file lookups).
    pub fn host_request(
        &mut self,
        io: &mut Io,
        kind: ActionKind,
        ty: &str,
        response: &str,
        fields: Value,
    ) -> RequestId {
        let pending = io.pending_action(kind);
        self.send(io, pending, ty, response, fields)
    }

    /// `agent.provider_subagents.delete.request` for this agent's children
    /// (daemon feature `providerSubagentDelete`).
    pub fn delete_subagents(&mut self, io: &mut Io, ids: Vec<String>) -> RequestId {
        let fields = json!({"parentAgentId": self.key.agent_id, "subagentIds": ids});
        let pending = io.pending_action(ActionKind::DeleteProviderSubagents { ids });
        self.send(
            io,
            pending,
            "agent.provider_subagents.delete.request",
            "agent.provider_subagents.delete.response",
            fields,
        )
    }

    /// Drops deleted children at once; the daemon's `remove` updates that
    /// follow are then no-ops.
    pub fn drop_subagents(&mut self, ids: &[String]) {
        if let Some(load) = &mut self.subagent_load {
            load.changed.extend(ids.iter().cloned());
        }
        let ids: HashSet<_> = ids.iter().map(String::as_str).collect();
        let deleted = |s: &Value| ids.contains(str_of(&s["id"]));
        if self.subagents.iter().any(deleted) {
            Rc::make_mut(&mut self.subagents).retain(|s| !deleted(s));
            self.notify();
        }
    }

    /// [host_request] sent to another host (a managed child that lives on a
    /// different host).
    pub fn request_on_host(
        &mut self,
        io: &mut Io,
        host_id: &str,
        kind: ActionKind,
        ty: &str,
        response: &str,
        mut fields: Value,
    ) -> RequestId {
        if let Some(obj) = fields.as_object_mut() {
            obj.insert("type".into(), Value::String(ty.to_owned()));
        }
        let id = io.core.request(host_id, fields, response);
        let pending = io.pending_action(kind);
        io.requests.insert(
            id.clone(),
            RequestRoute {
                key: self.key.clone(),
                pending,
                request_type: ty.to_owned(),
            },
        );
        id
    }

    /// [action] with an explicit deadline (permission responses: 15s,
    /// agent-panel.tsx respondToPermission timeoutMs).
    pub fn action_with_timeout(
        &mut self,
        io: &mut Io,
        kind: ActionKind,
        ty: &str,
        response: &str,
        fields: Value,
        timeout: std::time::Duration,
    ) -> RequestId {
        let mut body = fields;
        body["agentId"] = Value::String(self.key.agent_id.clone());
        body["type"] = Value::String(ty.to_owned());
        let id = io
            .core
            .request_with_timeout(&self.key.host_id, body, response, Some(timeout));
        let pending = io.pending_action(kind);
        io.requests.insert(
            id.clone(),
            RequestRoute {
                key: self.key.clone(),
                pending,
                request_type: ty.to_owned(),
            },
        );
        id
    }

    // ── membership ──────────────────────────────────────────────────────

    /// viewed-timeline-sync.ts reconcileMembership through the core's owned
    /// observation (`CoreHandle::observe`, Flutter `PsessClient.observe`):
    /// owned hosts get this chat's own subscription, legacy selective hosts
    /// the connection-wide member set, legacy broadcast hosts no RPC. The
    /// core restores it after every reconnect (`subscription.restored`).
    pub fn reconcile_membership(&mut self, io: &mut Io) {
        if self.disposed || !self.connected || self.visibility.suspended {
            return;
        }
        if self.observation.is_some() && !self.membership_needs_retry {
            return;
        }
        self.membership_generation += 1;
        let generation = self.membership_generation;
        self.membership_needs_retry = false;
        if let Some(previous) = self.observation.take() {
            io.core.cancel_request(&previous);
        }
        let id = io.core.observe(
            &self.key.host_id,
            json!({
                "type": "agent.timeline.set_subscription.request",
                "agentIds": if self.is_subagent() { &[][..] } else { std::slice::from_ref(&self.key.agent_id) },
                "subagents": self.key.subagent_id.as_ref().map(|subagent| {
                    vec![json!({"parentAgentId": self.key.agent_id, "subagentId": subagent})]
                }).unwrap_or_default(),
            }),
            "agent.timeline.set_subscription.response",
        );
        io.requests.insert(
            id.clone(),
            RequestRoute {
                key: self.key.clone(),
                pending: Pending::Membership { generation },
                request_type: "agent.timeline.set_subscription.request".to_owned(),
            },
        );
        self.observation = Some(id);
    }

    /// The observation's first snapshot (or its failure).
    pub fn on_membership_response(
        &mut self,
        io: &mut Io,
        request: &RequestId,
        generation: u64,
        result: Result<Value, CoreError>,
    ) {
        if self.disposed
            || generation != self.membership_generation
            || self.observation.as_ref() != Some(request)
        {
            if result.is_ok() {
                io.core.cancel_request(request);
            }
            return;
        }
        match result {
            Ok(_) => self.membership_acknowledged(io),
            Err(error) => {
                self.observation = None;
                if !self.connected {
                    return;
                }
                self.membership_failed(io, error.message);
            }
        }
    }

    /// `subscription.restored` / `subscription.error` for this chat's observation.
    pub fn on_subscription_event(&mut self, io: &mut Io, message: &Value) -> bool {
        let payload = get(message, "payload");
        let Some(observation) = self.observation.as_ref() else {
            return false;
        };
        if get(payload, "observationId") != observation.as_str() || self.disposed {
            return false;
        }
        match str_of(get(message, "type")) {
            "subscription.restored" => {
                // The core re-established membership after a reconnect.
                self.membership_acknowledged(io);
                true
            }
            "subscription.error" if self.connected => {
                io.core.cancel_request(observation);
                self.observation = None;
                let error = get(payload, "error");
                let message = non_empty_str(error)
                    .map(str::to_owned)
                    .unwrap_or_else(|| super::json::pretty(error));
                self.membership_failed(io, message);
                true
            }
            _ => false,
        }
    }

    fn membership_acknowledged(&mut self, io: &mut Io) {
        if self.subscribed || self.visibility.suspended {
            return;
        }
        self.subscribed = true;
        self.live_refresh_done = false;
        io.stop_timer(self.membership_retry);
        self.membership_retry = Timer::empty();
        self.membership_delay = None;
        if self.needs_manual_retry() && !self.manual_retry && !self.preparation_retry {
            // Reattaching after the visibility grace isn't a new connection.
            self.pending = false;
            if self.catch_up != Some(CatchUp::Unavailable) {
                self.error = None;
            }
            self.notify();
        } else {
            // A fetch already in flight at suspension cannot stand in for the resume.
            self.request_refresh(io);
        }
        self.refresh_subagents(io);
    }

    fn membership_failed(&mut self, io: &mut Io, failure: String) {
        self.subscribed = false;
        self.membership_needs_retry = true;
        let delay = next_retry_delay(self.membership_delay);
        self.membership_delay = Some(delay);
        io.stop_timer(self.membership_retry);
        self.membership_retry = if self.visibility.suspended {
            Timer::empty()
        } else {
            io.start_timeout(&self.key, delay)
        };
        self.set_error(failure);
    }

    pub(crate) fn timers(&self) -> [Timer; 3] {
        [
            self.membership_retry,
            self.catch_up_retry,
            self.hidden_timer,
        ]
    }

    pub fn on_timer(&mut self, io: &mut Io, event: &makepad_widgets::Event) -> bool {
        let mut hit = false;
        if self.hidden_timer.is_event(event).is_some() {
            self.hidden_timer = Timer::empty();
            hit = true;
            if self.visibility.expire() {
                self.suspend_membership(io);
            }
        }
        if self.membership_retry.is_event(event).is_some() {
            self.membership_retry = Timer::empty();
            hit = true;
            if !self.disposed && self.connected {
                self.reconcile_membership(io);
            }
        }
        if self.catch_up_retry.is_event(event).is_some() {
            self.catch_up_retry = Timer::empty();
            hit = true;
            // Both a failed page and a readable page without a live snapshot
            // retry from the last accepted cursor, never by resending a draft.
            self.start_catch_up(io, false, false);
        }
        hit
    }

    /// viewed-timeline-sync.ts setConnected. Disconnect keeps the obligation:
    /// the chat returns to pending and catches up once membership is restored.
    pub fn connection_changed(&mut self, io: &mut Io, ready: bool) {
        if ready == self.connected {
            return;
        }
        self.connected = ready;
        self.membership_generation += 1;
        io.stop_timer(self.membership_retry);
        self.membership_retry = Timer::empty();
        self.membership_delay = None;
        if !ready {
            // The core restores acknowledged observations only. A first observe
            // queued while the socket was closing can still be awaiting admission.
            if !self.subscribed
                && let Some(id) = self.observation.take()
            {
                io.requests.remove(&id);
                io.core.cancel_request(&id);
            }
            self.subscribed = false;
            self.cancel_catch_up(io);
            self.pending = true;
            self.error = None;
            self.manual_retry = false;
            self.preparation_retry = false;
            self.cancel_loads(io);
            self.flush_buffer();
            self.cancel_subagent_load(io);
            // Reconnect establishes a bounded tail, even if the old socket
            // ended mid-gap. A queued snapshot cannot authorize the new link.
            self.gap_pending = false;
            self.snapshot_source = SnapshotSource::Unknown;
            let agent = Arc::make_mut(&mut self.agent);
            if let Some(fields) = agent.as_object_mut() {
                fields.remove("liveProviderTasks");
                if let Some(features) = fields.get_mut("features").and_then(Value::as_array_mut) {
                    features.retain(|feature| feature["id"] != "omp_plan_mode");
                }
            }
            if let Some(extra) = agent
                .pointer_mut("/runtimeInfo/extra")
                .and_then(Value::as_object_mut)
            {
                extra.remove("ompExtensionUi");
                extra.remove("ompSession");
                extra.remove("ompPaused");
                extra.remove("ompPasteAutoFileThreshold");
                extra.remove("ompThinkingOptions");
            }
            self.project();
        } else if self.observation.is_none() {
            // Never acknowledged (or released after a failure): subscribe again.
            self.membership_needs_retry = false;
            self.reconcile_membership(io);
        }
        // Otherwise the core restores the observation and reports
        // subscription.restored, which starts the catch-up.
        self.notify();
    }

    /// A short tab switch keeps delivery continuous. Only a return after the
    /// last view's grace expired establishes membership and catches up again.
    pub fn set_visible(&mut self, io: &mut Io, visible: bool) {
        if self.disposed {
            return;
        }
        let change = self.visibility.update(visible);
        if visible {
            io.stop_timer(self.hidden_timer);
            self.hidden_timer = Timer::empty();
        }
        match change {
            VisibilityChange::Grace if self.is_subagent() => self.hide_child(io),
            VisibilityChange::Grace => {
                self.hidden_timer = io.start_timeout(&self.key, HIDDEN_SUBSCRIPTION_GRACE);
            }
            VisibilityChange::Resume => {
                if !self.needs_manual_retry() {
                    self.pending = true;
                    self.error = None;
                }
                self.membership_delay = None;
                self.catch_up_delay = None;
                self.reconcile_membership(io);
                self.notify();
            }
            VisibilityChange::None => {}
        }
    }

    /// Home also shortens the grace of tabs hidden just before leaving.
    /// Only the viewer is released, never the daemon's running turn.
    pub(super) fn enter_background(&mut self, io: &mut Io) {
        if self.disposed || self.visibility.suspended {
            return;
        }
        self.visibility.update(false);
        if self.is_subagent() {
            return self.hide_child(io);
        }
        io.stop_timer(self.hidden_timer);
        self.hidden_timer = io.start_timeout(&self.key, BACKGROUND_SUBSCRIPTION_GRACE);
    }

    /// A mobile suspension can interrupt delivery before a grace timer fires.
    /// If membership survived, foreground still probes authoritative history.
    pub fn resume_foreground(&mut self, io: &mut Io) {
        if self.visibility.visible && self.can_catch_up() && !self.needs_manual_retry() {
            self.pending = true;
            self.error = None;
            self.request_refresh(io);
            self.notify();
        }
    }

    // A quick tour through child tabs must not leave a page chain or live
    // subscription behind for every child. Resume from the last accepted cursor.
    fn hide_child(&mut self, io: &mut Io) {
        self.visibility.expire();
        self.cancel_catch_up(io);
        self.cancel_loads(io);
        self.buffer.clear();
        self.manual_retry = false;
        self.preparation_retry = false;
        self.suspend_membership(io);
    }

    fn suspend_membership(&mut self, io: &mut Io) {
        self.cancel_subagent_load(io);
        self.membership_generation += 1;
        self.subscribed = false;
        self.membership_needs_retry = false;
        self.snapshot_source = SnapshotSource::Unknown;
        io.stop_timer(self.membership_retry);
        self.membership_retry = Timer::empty();
        io.stop_timer(self.catch_up_retry);
        self.catch_up_retry = Timer::empty();
        if let Some(id) = self.observation.take() {
            io.requests.remove(&id);
            io.core.cancel_request(&id);
        }
        // Keep active requests, canonical/optimistic rows and their generation.
        // Unsent catch-ups no longer need to keep an invisible agent resident.
        self.queue
            .retain(|op| !matches!(op, LoadOp::CatchUp { .. }));
        if !self.needs_manual_retry()
            && !matches!(
                self.active.as_ref().map(|a| &a.op),
                Some(LoadOp::CatchUp { .. })
            )
        {
            self.catch_up = None;
        }
        self.gap_pending = false;
        self.refresh_pending = false;
        self.notify();
    }

    /// viewed-timeline-sync.ts retryVisibleAgentTimeline: the sync-error
    /// callout's retry owns a `retrying` state until the attempt settles.
    pub fn retry_sync(&mut self, io: &mut Io) {
        if self.disposed || self.manual_retry || !self.connected || self.visibility.suspended {
            return;
        }
        let failed = matches!(self.catch_up, Some(CatchUp::Error | CatchUp::Unavailable));
        if !failed && !self.membership_needs_retry {
            return;
        }
        self.manual_retry = true;
        self.notify();
        if !self.subscribed {
            io.stop_timer(self.membership_retry);
            self.membership_retry = Timer::empty();
            self.membership_delay = None;
            self.reconcile_membership(io);
        } else {
            self.start_catch_up(io, false, true);
        }
    }

    /// Retry a failed provider preparation: any parent timeline fetch
    /// restarts it on the host; saved history stays on screen.
    pub fn retry_preparation(&mut self, io: &mut Io) {
        if self.disposed
            || self.is_subagent()
            || self.manual_retry
            || self.preparation_retry
            || self.execution() != ExecutionStatus::Failed
        {
            return;
        }
        self.preparation_retry = true;
        self.notify();
        self.request_refresh(io);
    }

    pub fn retry_child_refresh(&mut self, io: &mut Io) {
        if self.disposed || self.preparation_retry || self.child_refresh_error().is_none() {
            return;
        }
        self.preparation_retry = true;
        self.notify();
        self.request_refresh(io);
    }

    pub(super) fn child_status_pending(&self) -> bool {
        self.key.subagent_id.as_ref().is_some_and(|id| {
            self.subagent_load
                .as_ref()
                .is_some_and(|load| !load.changed.contains(id))
        })
    }

    fn cancel_subagent_load(&mut self, io: &mut Io) {
        if let Some(load) = self.subagent_load.take() {
            io.requests.remove(&load.request);
            io.core.cancel_request(&load.request);
        }
    }

    /// A child needs its own status and the rows it can open, not its siblings.
    fn refresh_subagents(&mut self, io: &mut Io) {
        if self.disposed || !io.supports("providerSubagents") {
            return;
        }
        self.cancel_subagent_load(io);
        let mut fields = json!({"parentAgentId": self.key.agent_id});
        if let Some(id) = &self.key.subagent_id {
            fields["viewSubagentId"] = json!(id);
        }
        let request = self.send(
            io,
            Pending::Subagents,
            "agent.provider_subagents.list.request",
            "agent.provider_subagents.list.response",
            fields,
        );
        self.subagent_load = Some(SubagentLoad {
            request,
            changed: HashSet::new(),
        });
    }

    pub fn on_subagents(
        &mut self,
        request: &RequestId,
        result: Result<Value, CoreError>,
    ) -> Option<Rc<Vec<Value>>> {
        let load = self
            .subagent_load
            .take_if(|load| load.request == *request)?;
        let Ok(mut body) = result else {
            if self.is_subagent() {
                self.notify();
            }
            return None;
        };
        let mut children = body
            .get_mut("subagents")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        if let Some(id) = self.key.subagent_id.as_deref() {
            children.retain(|child| child["id"] == id || child["parentSubagentId"] == id);
        }
        if !load.changed.is_empty() {
            let changed = |child: &Value| load.changed.contains(str_of(&child["id"]));
            children.retain(|child| !changed(child));
            children.extend(
                self.subagents
                    .iter()
                    .filter(|child| changed(child))
                    .cloned(),
            );
        }
        if let Some(id) = self.key.subagent_id.as_deref()
            && let Some(child) = children.iter().find(|child| child["id"] == id)
        {
            self.child_refresh = child["nativeRefresh"].clone();
        }
        self.subagents = Rc::new(children);
        self.notify();
        Some(self.subagents.clone())
    }

    // ── catch-up ────────────────────────────────────────────────────────

    fn can_catch_up(&self) -> bool {
        !self.disposed && self.connected && self.subscribed && !self.visibility.suspended
    }

    // A saved page can succeed even though the provider cannot load its native
    // transcript. Fetching again automatically also restarts that preparation.
    fn needs_manual_retry(&self) -> bool {
        match self.catch_up {
            Some(CatchUp::Unavailable) => true,
            Some(CatchUp::Complete) if self.history_saved => self.preparation_unavailable(),
            _ => false,
        }
    }

    fn cancel_catch_up(&mut self, io: &mut Io) {
        self.catch_up_generation += 1;
        io.stop_timer(self.catch_up_retry);
        self.catch_up_retry = Timer::empty();
        self.catch_up = None;
        self.gap_pending = false;
        self.refresh_pending = false;
    }

    /// One more resume after the running catch-up (or now).
    fn request_refresh(&mut self, io: &mut Io) {
        if self.catch_up == Some(CatchUp::Running) {
            self.refresh_pending = true;
            return;
        }
        self.start_catch_up(io, false, true);
    }

    fn schedule_catch_up_retry(&mut self, io: &mut Io) {
        if !self.visibility.suspended && self.catch_up_retry.is_empty() {
            let delay = next_retry_delay(self.catch_up_delay);
            self.catch_up_delay = Some(delay);
            self.catch_up_retry = io.start_timeout(&self.key, delay);
        }
    }

    /// Explicit refreshes restart backoff; a timer continues the existing series.
    fn start_catch_up(&mut self, io: &mut Io, gap: bool, reset_backoff: bool) {
        if !self.can_catch_up() {
            if gap {
                self.gap_pending = true;
            }
            return;
        }
        let gap = gap || self.gap_pending;
        if self.catch_up == Some(CatchUp::Running) {
            // The running fetch owns the request; the gap runs next.
            self.gap_pending |= gap;
            return;
        }
        io.stop_timer(self.catch_up_retry);
        self.catch_up_retry = Timer::empty();
        if reset_backoff {
            self.catch_up_delay = None;
        }
        self.catch_up_generation += 1;
        let generation = self.catch_up_generation;
        self.catch_up = Some(CatchUp::Running);
        self.pending |= gap || self.refresh_pending;
        self.gap_pending = false;
        self.refresh_pending = false;
        self.enqueue(io, LoadOp::CatchUp { generation, gap });
    }

    /// The core skipped replayable updates, but this session still owns its
    /// live subscription. Walk forward from the last accepted cursor, even
    /// if the dropped messages were the final ones in the stream.
    pub fn recover_delivery_gap(&mut self, io: &mut Io) {
        if !self.disposed && !self.visibility.suspended && !self.needs_manual_retry() {
            self.pending = true;
            self.gap_pending = true;
            self.recover_if_needed(io);
            self.notify();
        }
    }

    fn owns_catch_up(&self, generation: u64) -> bool {
        // Suspension never invalidates an already-issued history response.
        !self.disposed && self.connected && self.catch_up_generation == generation
    }

    /// Bring the conversation current after a local action.
    pub fn reload(&mut self, io: &mut Io) {
        self.request_refresh(io);
    }

    /// timeline-replacement.ts requestTimelineReplacement: one latest tail.
    pub fn refresh_tail(&mut self, io: &mut Io) {
        self.enqueue(
            io,
            LoadOp::Tail {
                force_replace: false,
            },
        );
    }

    /// use-load-older-agent-history.ts: one `before` page.
    pub fn older(&mut self, io: &mut Io) {
        self.enqueue(io, LoadOp::Older { reveal: None });
    }

    /// Page older history until [seq] is loaded (chat find, outline jumps).
    pub fn reveal(&mut self, io: &mut Io, seq: i64) -> Rc<Cell<Option<bool>>> {
        let result = Rc::new(Cell::new(None));
        self.enqueue(
            io,
            LoadOp::Older {
                reveal: Some(Reveal {
                    seq,
                    result: Rc::downgrade(&result),
                }),
            },
        );
        result
    }

    fn enqueue(&mut self, io: &mut Io, op: LoadOp) {
        self.queue.push_back(op);
        self.pump(io);
    }

    /// `_loads` serialization: one load at a time; live events buffer while
    /// it runs and replay when it settles.
    fn pump(&mut self, io: &mut Io) {
        while self.active.is_none() {
            let Some(op) = self.queue.pop_front() else {
                return;
            };
            if self.disposed {
                self.queue.clear();
                return;
            }
            if matches!(&op, LoadOp::Older { reveal: Some(r) } if r.result.strong_count() == 0) {
                continue;
            }
            if !self.loading {
                self.loading = true;
                self.notify();
            }
            let mut active = ActiveLoad {
                op: op.clone(),
                request: None,
                fallback_to_latest_tail: false,
                forced_tail: false,
                previous_start: None,
            };
            match op {
                LoadOp::CatchUp { generation, gap } => {
                    if !self.owns_catch_up(generation) {
                        self.finish_load(io);
                        continue;
                    }
                    active.fallback_to_latest_tail = !gap && self.end_cursor.is_some();
                    let direction = if self.end_cursor.is_none() {
                        "tail"
                    } else {
                        "after"
                    };
                    active.request = Some(self.fetch(io, direction, false));
                }
                LoadOp::Tail { force_replace } => {
                    active.request = Some(self.fetch(io, "tail", force_replace));
                }
                LoadOp::Older { reveal } => {
                    let wanted = self.has_older
                        && match &reveal {
                            None => self.start_cursor.is_some(),
                            Some(r) => self.start_cursor.as_ref().is_none_or(|c| c.seq > r.seq),
                        };
                    if !wanted {
                        if let Some(r) = reveal {
                            r.finish(true);
                        }
                        self.finish_load(io);
                        continue;
                    }
                    active.previous_start = self.start_cursor.as_ref().map(|c| c.seq);
                    active.request = Some(self.fetch_older(io, reveal.map(|r| r.seq)));
                }
            }
            self.active = Some(active);
        }
    }

    fn fetch(&mut self, io: &mut Io, direction: &'static str, force_replace: bool) -> RequestId {
        self.fetch_page(io, direction, force_replace, self.page_size())
    }

    fn page_size(&self) -> i64 {
        if self.is_subagent() {
            CHILD_PAGE_SIZE
        } else {
            TIMELINE_FETCH_PAGE_SIZE
        }
    }

    /// One `before` page: the usual size, or up to [REVEAL_PAGE_SIZE] rows towards
    /// the sequence number to reveal.
    fn fetch_older(&mut self, io: &mut Io, reveal: Option<i64>) -> RequestId {
        let limit = match (reveal, &self.start_cursor) {
            // No more rows than sequence numbers lie between the window and the target.
            (Some(seq), Some(start)) => (start.seq - seq).clamp(self.page_size(), REVEAL_PAGE_SIZE),
            _ => self.page_size(),
        };
        self.fetch_page(io, "before", false, limit)
    }

    fn fetch_page(
        &mut self,
        io: &mut Io,
        direction: &'static str,
        force_replace: bool,
        limit: i64,
    ) -> RequestId {
        let generation = self.generation;
        let cursor = if direction == "before" {
            self.start_cursor.as_ref()
        } else {
            self.end_cursor.as_ref()
        };
        let mut fields = if let Some(subagent) = &self.key.subagent_id {
            json!({"parentAgentId": self.key.agent_id, "subagentId": subagent})
        } else {
            json!({"agentId": self.key.agent_id, "projection": "projected"})
        };
        let obj = fields.as_object_mut().expect("object");
        obj.insert("direction".into(), json!(direction));
        obj.insert("limit".into(), json!(limit));
        if direction != "tail"
            && let Some(cursor) = cursor
        {
            obj.insert("cursor".into(), cursor.to_json());
        }
        let (ty, response) = if self.is_subagent() {
            (
                "agent.provider_subagents.timeline.get.request",
                "agent.provider_subagents.timeline.get.response",
            )
        } else {
            (
                "fetch_agent_timeline_request",
                "fetch_agent_timeline_response",
            )
        };
        self.send(
            io,
            Pending::Fetch {
                direction,
                force_replace,
                generation,
            },
            ty,
            response,
            fields,
        )
    }

    /// A fetch response for the active load.
    pub fn on_fetch(
        &mut self,
        io: &mut Io,
        request: &RequestId,
        direction: &'static str,
        force_replace: bool,
        generation: u64,
        result: Result<Value, CoreError>,
    ) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        if active.request.as_ref() != Some(request) {
            self.active = Some(active);
            return;
        }
        active.request = None;
        let mut page = match result {
            Ok(page) => page,
            Err(error) => {
                self.load_failed(io, active, error.message);
                return;
            }
        };
        let needs_tail = !self.disposed
            && generation == self.generation
            && self.apply_page(direction, &mut page, force_replace) == PageOutcome::NeedsTail;
        match active.op.clone() {
            LoadOp::CatchUp {
                generation: owner, ..
            } => {
                if !self.owns_catch_up(owner) {
                    self.finish_load(io);
                    return;
                }
                if active.forced_tail {
                    self.catch_up_complete(io);
                    return;
                }
                let has_newer = is_true(get(&page, "hasNewer"));
                if has_newer && !needs_tail && !get(&page, "endCursor").is_object() {
                    let message = format!(
                        "Timeline page for {} hasNewer without an end cursor",
                        self.key.agent_id
                    );
                    self.load_failed(io, active, message);
                    return;
                }
                if has_newer || needs_tail {
                    if active.fallback_to_latest_tail || needs_tail {
                        active.forced_tail = true;
                        active.request = Some(self.fetch(io, "tail", true));
                    } else {
                        // Paint the accepted gap page in this GUI batch, not when
                        // the last network response arrives. A forced tail above
                        // replaces the intermediate window instead.
                        self.projection_pending = true;
                        active.fallback_to_latest_tail = false;
                        active.request = Some(self.fetch(io, "after", false));
                    }
                    self.active = Some(active);
                    return;
                }
                self.catch_up_complete(io);
            }
            LoadOp::Tail { .. } => self.finish_load(io),
            LoadOp::Older { reveal } => {
                if let Some(reveal) = reveal {
                    let start = self.start_cursor.as_ref().map(|c| c.seq);
                    let more = !self.disposed
                        && reveal.result.strong_count() != 0
                        && self.has_older
                        && start.is_none_or(|s| s > reveal.seq)
                        && start != active.previous_start;
                    if more {
                        self.projection_pending = true;
                        active.previous_start = start;
                        active.request = Some(self.fetch_older(io, Some(reveal.seq)));
                        self.active = Some(active);
                        return;
                    }
                    reveal.finish(true);
                }
                self.finish_load(io);
            }
        }
    }

    fn load_failed(&mut self, io: &mut Io, active: ActiveLoad, message: String) {
        match active.op {
            LoadOp::CatchUp { generation, gap } => {
                if !self.disposed && generation == self.catch_up_generation {
                    self.gap_pending |= gap;
                    io.stop_timer(self.catch_up_retry);
                    self.catch_up_retry = Timer::empty();
                    log_sync_failure(&self.key, &message);
                    if omp_history_unavailable(&message) {
                        self.catch_up = Some(CatchUp::Unavailable);
                        self.catch_up_delay = None;
                        self.snapshot_source = SnapshotSource::Unknown;
                    } else {
                        self.catch_up = Some(CatchUp::Error);
                        self.schedule_catch_up_retry(io);
                    }
                    self.set_error(message);
                }
            }
            LoadOp::Tail { .. } => log_sync_failure(&self.key, &message),
            LoadOp::Older { reveal } => match reveal {
                // A reveal's failure is its caller's (find / outline).
                Some(reveal) => reveal.finish(false),
                // A failed older page is a toast, never a timeline sync error.
                None => self.older_failures += 1,
            },
        }
        self.finish_load(io);
    }

    fn catch_up_complete(&mut self, io: &mut Io) {
        self.catch_up = Some(CatchUp::Complete);
        // The final buffered event can itself expose a gap or finish provider
        // preparation. Don't publish Ready or release a handoff before replay.
        self.finish_load(io);
        if self.catch_up != Some(CatchUp::Complete) || !self.can_catch_up() {
            return;
        }
        self.pending = false;
        // viewed-timeline-sync.ts onCatchUpEnded → create-flow-store clearByAgent.
        self.ended_create_handoff = true;
        self.error = None;
        self.manual_retry = false;
        self.notify();
    }

    fn finish_load(&mut self, io: &mut Io) {
        self.active = None;
        self.loading = false;
        self.flush_buffer();
        self.project();
        self.recover_if_needed(io);
        self.pump(io);
    }

    fn flush_buffer(&mut self) {
        let pending = std::mem::take(&mut self.buffer);
        for event in pending {
            // The host reads the agent snapshot after selecting the page. An
            // earlier directory update cannot roll that snapshot back.
            if event["type"] == "agent_update"
                && let (Some(incoming), Some(current)) = (
                    event["payload"]["agent"]["updatedAt"].as_str(),
                    self.agent["updatedAt"].as_str(),
                )
                && incoming < current
            {
                continue;
            }
            self.apply_event_inner(&event);
        }
    }

    fn set_error(&mut self, failure: String) {
        self.manual_retry = false;
        self.preparation_retry = false;
        self.pending = false;
        self.error = Some(if failure.is_empty() {
            super::i18n::t("agentPanel.states.timelineSyncFailed")
        } else {
            failure
        });
        self.notify();
    }

    // ── authoritative pages ─────────────────────────────────────────────

    /// session-stream-reducers.ts processTimelineResponse.
    fn apply_page(
        &mut self,
        direction: &str,
        result: &mut Value,
        force_replace: bool,
    ) -> PageOutcome {
        let next_epoch = str_of(get(result, "epoch")).to_owned();
        let row_key = if self.is_subagent() {
            "rows"
        } else {
            "entries"
        };
        let mut incoming = result
            .get_mut(row_key)
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        incoming.retain_mut(|row| {
            if !row.is_object() {
                return false;
            }
            let start = int_or(get(row, "seqStart"), int_of(get(row, "seq")));
            let end = int_or(get(row, "seqEnd"), start);
            if row["seqStart"].as_i64() != Some(start) {
                row["seqStart"] = json!(start);
            }
            if row["seqEnd"].as_i64() != Some(end) {
                row["seqEnd"] = json!(end);
            }
            true
        });
        let page_start = if get(result, "startCursor").is_object() {
            Some(int_of(get(get(result, "startCursor"), "seq")))
        } else {
            incoming
                .iter()
                .map(|row| int_of(get(row, "seqStart")))
                .min()
        };
        let page_end = if get(result, "endCursor").is_object() {
            Some(int_of(get(get(result, "endCursor"), "seq")))
        } else {
            incoming.iter().map(|row| int_of(get(row, "seqEnd"))).max()
        };
        let local_end = self.end_cursor.as_ref().map(|c| c.seq);
        let local_start = self.start_cursor.as_ref().map(|c| c.seq);

        enum Mode {
            Replace,
            Append,
            Prepend,
            Discard,
        }
        let mode = if force_replace || is_true(get(result, "reset")) {
            Mode::Replace
        } else if direction == "tail" {
            // deriveBootstrapTailTimelinePolicy / deriveResumeTailPolicy.
            let window_max = int_of(get(get(result, "window"), "maxSeq"));
            match local_end {
                _ if !self.synced
                    || self.epoch.is_none()
                    || self.epoch.as_deref() != Some(next_epoch.as_str()) =>
                {
                    Mode::Replace
                }
                None => Mode::Replace,
                Some(end) if window_max == end => Mode::Discard,
                Some(end) if window_max < end => Mode::Replace,
                Some(end) if page_start.is_some_and(|s| s <= end + 1) => {
                    incoming.retain(|row| int_of(get(row, "seqEnd")) > end);
                    Mode::Append
                }
                Some(_) => Mode::Replace,
            }
        } else if direction == "after" {
            // A restored checkpoint may be behind our cursor. A discontinuous
            // or stalled page also cannot be repaired by repeating that cursor.
            // Keep the displayed range until one bounded tail replaces it.
            if let Some(local) = local_end {
                let max = result["window"]["maxSeq"].as_i64();
                let advanced = page_end.is_some_and(|end| end > local) && page_start.is_some();
                let more = result["hasNewer"] == true || max.is_some_and(|end| end > local);
                if self.epoch.as_deref() != Some(next_epoch.as_str())
                    || max.is_some_and(|end| end < local)
                    || page_start.is_some_and(|start| start > local.saturating_add(1))
                    || (more && !advanced)
                {
                    return PageOutcome::NeedsTail;
                }
                if advanced {
                    Mode::Append
                } else {
                    Mode::Discard
                }
            } else if page_start.is_none() || page_end.is_none() {
                Mode::Discard
            } else if self.synced {
                Mode::Append
            } else {
                Mode::Replace
            }
        } else {
            // acceptOlderTimelineUnits: only a page adjacent to the history start.
            match (local_start, page_end) {
                (Some(start), Some(end))
                    if self.epoch.as_deref() == Some(next_epoch.as_str()) && end == start - 1 =>
                {
                    Mode::Prepend
                }
                _ => Mode::Discard,
            }
        };

        match mode {
            Mode::Replace => {
                self.rows = incoming.into_iter().map(Rc::new).collect();
                self.prepended = 0;
                self.fold = TimelineFold::default();
                // A bounded replacement says nothing about earlier tasks. A rewind or
                // a different epoch, on the other hand, must never inherit our list.
                let previous = self.tasks.take().filter(|todo| {
                    self.epoch.as_deref() == Some(next_epoch.as_str())
                        && result["hasOlder"] == true
                        && page_start.is_some_and(|start| int_of(&todo["seqEnd"]) < start)
                });
                self.tasks = result
                    .get_mut("latestTodo")
                    .filter(|row| row["item"]["type"] == "todo" && row["item"]["items"].is_array())
                    .map(|row| Rc::new(row.take()))
                    .or(previous);
                self.trim_at = TRIM_ENTRIES;
                if self.epoch.as_deref() != Some(next_epoch.as_str()) {
                    self.turns = Rc::new(HashMap::new());
                } else {
                    self.prune_turns();
                }
                self.epoch = Some(next_epoch.clone());
                self.start_cursor = page_start.map(|seq| Cursor {
                    epoch: next_epoch.clone(),
                    seq,
                });
                self.end_cursor = page_end.map(|seq| Cursor {
                    epoch: next_epoch.clone(),
                    seq,
                });
                self.has_older = is_true(get(result, "hasOlder"));
            }
            Mode::Append => {
                self.merge(incoming);
                self.epoch = Some(next_epoch.clone());
                if let Some(end) = page_end
                    && local_end.is_none_or(|local| end > local)
                {
                    self.end_cursor = Some(Cursor {
                        epoch: next_epoch.clone(),
                        seq: end,
                    });
                }
                if self.start_cursor.is_none()
                    && let Some(start) = page_start
                {
                    self.start_cursor = Some(Cursor {
                        epoch: next_epoch.clone(),
                        seq: start,
                    });
                    self.has_older = is_true(get(result, "hasOlder"));
                }
            }
            Mode::Prepend => {
                let boundary = local_start.expect("adjacent history");
                let disjoint = incoming.is_sorted_by_key(|row| int_of(&row["seqStart"]))
                    && incoming.iter().all(|row| {
                        int_of(&row["seqEnd"]) < boundary
                            && Self::ranges(row).all(|(_, end)| end < boundary)
                    });
                if disjoint {
                    self.prepended += incoming.len();
                    self.rows.reserve(incoming.len());
                    for row in incoming.into_iter().rev() {
                        self.rows.push_front(Rc::new(row));
                    }
                } else {
                    self.merge(incoming);
                }
                let seq = page_start.or(local_start).unwrap_or_default();
                self.start_cursor = Some(Cursor {
                    epoch: next_epoch.clone(),
                    seq,
                });
                self.has_older = is_true(get(result, "hasOlder"));
            }
            Mode::Discard => {}
        }
        // Record the active turn in the installed epoch, not the one we just replaced.
        if let Some(agent) = result.get_mut("agent").filter(|agent| agent.is_object()) {
            self.set_agent(agent.take());
        }
        if direction != "before" {
            self.synced = true;
            self.has_newer = is_true(get(result, "hasNewer"));
        }
        if !self.is_subagent() && direction != "before" {
            // A retried preparation settles with the fetch that restarted it.
            self.preparation_retry = false;
            self.history_saved = get(result, "historySource") == "saved";
        }
        if self.is_subagent() && direction != "before" {
            self.preparation_retry = false;
            self.child_refresh = get(result, "nativeRefresh").clone();
        }
        self.notify();
        PageOutcome::Accepted
    }

    /// Live delivery and buffered replay share one recovery decision. A gap
    /// also satisfies a parked resume or saved-to-live refresh, never vice versa.
    fn recover_if_needed(&mut self, io: &mut Io) {
        if !self.can_catch_up() || self.catch_up == Some(CatchUp::Error) {
            return;
        }
        let recheck = self.catch_up == Some(CatchUp::Complete)
            && self.snapshot_source == SnapshotSource::Persisted
            && !self.is_subagent()
            && !self.archived();
        if !recheck
            && self.catch_up == Some(CatchUp::Complete)
            && self.catch_up_delay.take().is_some()
        {
            io.stop_timer(self.catch_up_retry);
            self.catch_up_retry = Timer::empty();
        }
        if self.needs_manual_retry() {
            return;
        }
        if self.history_saved
            && self.snapshot_source == SnapshotSource::Live
            && !self.live_refresh_done
        {
            self.live_refresh_done = true;
            self.refresh_pending = true;
        }
        if self.gap_pending || self.refresh_pending {
            self.start_catch_up(io, self.gap_pending, true);
        } else if recheck {
            // A contended host may return last_persisted even for live history.
            // An idle agent need not publish another event when the lock clears.
            self.schedule_catch_up_retry(io);
        }
    }

    fn ranges(row: &Value) -> impl Iterator<Item = (i64, i64)> + '_ {
        let ranges = list(get(row, "sourceSeqRanges"));
        let single = ranges
            .is_empty()
            .then(|| (int_of(get(row, "seqStart")), int_of(get(row, "seqEnd"))));
        ranges
            .iter()
            .map(|r| (int_of(get(r, "startSeq")), int_of(get(r, "endSeq"))))
            .chain(single)
    }

    /// A projected row can grow across a cursor. Replace its covered live
    /// chunks, not merely the row with the same start.
    fn merge(&mut self, incoming: Vec<Value>) {
        let Some(first) = incoming.first() else {
            return;
        };
        // A projected page is in display order. If every row starts beyond
        // our cursor, keep the existing fold and only consume the new suffix.
        if let Some(end) = &self.end_cursor
            && int_of(get(first, "seqStart")) > end.seq
            && incoming.is_sorted_by_key(|row| int_of(get(row, "seqStart")))
        {
            self.rows.extend(incoming.into_iter().map(Rc::new));
            return;
        }
        let mut coverage: Vec<(i64, i64)> = incoming.iter().flat_map(Self::ranges).collect();
        coverage.sort_unstable_by_key(|r| r.0);
        coverage.dedup_by(|next, last| {
            if next.0 > last.1.saturating_add(1) {
                return false;
            }
            last.1 = last.1.max(next.1);
            true
        });
        self.rows.retain(|row| {
            !Self::ranges(row).any(|range| {
                let i = coverage.partition_point(|covered| covered.1 < range.0);
                i < coverage.len() && coverage[i].0 <= range.1
            })
        });
        self.rows.extend(incoming.into_iter().map(Rc::new));
        // Stable sort (mergeSort).
        self.rows
            .make_contiguous()
            .sort_by_key(|row| int_of(get(row, "seqStart")));
        self.prepended = 0;
        self.fold.reset();
    }

    // ── live events ─────────────────────────────────────────────────────

    /// Whether a host event concerns this conversation (`ChatController._event`).
    pub fn wants(&self, message: &Value) -> bool {
        let payload = get(message, "payload");
        let id = self.key.agent_id.as_str();
        if matches!(
            message["type"].as_str(),
            Some("agent_stream" | "agent.timeline.replacement")
        ) {
            if self.is_subagent() || self.visibility.suspended || payload["agentId"] != id {
                return false;
            }
            // A queue drain can have its own subscription to this parent.
            // Its independent stream may lag ours, even past Stop.
            if payload["subscriptionId"].is_string() {
                return self.observation.as_ref().is_some_and(|id| {
                    list(&message["observations"])
                        .iter()
                        .any(|v| v == id.as_str())
                });
            }
            return true;
        }
        if message["type"] == "agent.provider_subagents.update" {
            if payload["kind"] == "timeline" {
                return !self.visibility.suspended
                    && payload["parentAgentId"] == id
                    && self
                        .key
                        .subagent_id
                        .as_deref()
                        .is_some_and(|sub| payload["subagentId"] == sub);
            }
            if let Some(sub) = self.key.subagent_id.as_deref() {
                if self.visibility.suspended {
                    return false;
                }
                // Before the snapshot arrives even an unrelated upsert may
                // supersede a former descendant. Afterwards skip it entirely.
                if payload["kind"] == "upsert" && self.subagent_load.is_none() {
                    let child = &payload["subagent"];
                    return child["parentAgentId"] == id
                        && (child["id"] == sub
                            || child["parentSubagentId"] == sub
                            || self.subagents.iter().any(|row| row["id"] == child["id"]));
                }
            }
        }
        get(payload, "agentId") == id
            || get(get(payload, "agent"), "id") == id
            || get(payload, "parentAgentId") == id
            || get(get(payload, "subagent"), "parentAgentId") == id
    }

    /// Applies ordered live state now; the store publishes projection once per GUI batch.
    pub fn on_event(&mut self, io: &mut Io, message: &Value) {
        if self.disposed || !self.wants(message) {
            return;
        }
        if self.loading {
            let payload = &message["payload"];
            if self.buffer.len() >= LIVE_BUFFER_LIMIT
                && payload["seq"].is_i64()
                && payload["epoch"].is_string()
                && ((message["type"] == "agent_stream" && payload["event"]["type"] == "timeline")
                    || (message["type"] == "agent.provider_subagents.update"
                        && payload["kind"] == "timeline"))
            {
                self.gap_pending = true;
            } else {
                self.buffer.push(message.clone());
            }
            return;
        }
        self.apply_event_inner(message);
        self.projection_pending = true;
        self.recover_if_needed(io);
    }

    fn apply_event_inner(&mut self, message: &Value) {
        let p = get(message, "payload");
        let ty = str_of(get(message, "type"));
        let id = self.key.agent_id.as_str();
        if ty == "agent.provider_subagents.update" {
            let kind = get(p, "kind");
            if kind == "upsert" {
                let child = get(p, "subagent");
                if get(child, "parentAgentId") == id {
                    if let Some(load) = &mut self.subagent_load {
                        load.changed.insert(str_of(&child["id"]).to_owned());
                    }
                    if let Some(sub) = self.key.subagent_id.as_deref()
                        && child["id"] != sub
                        && child["parentSubagentId"] != sub
                    {
                        // A previously visible descendant may have moved to another parent.
                        if let Some(index) =
                            self.subagents.iter().position(|s| s["id"] == child["id"])
                        {
                            Rc::make_mut(&mut self.subagents).remove(index);
                            self.notify();
                        }
                        return;
                    }
                    let children = Rc::make_mut(&mut self.subagents);
                    if let Some(current) = children.iter_mut().find(|s| s["id"] == child["id"]) {
                        *current = child.clone();
                    } else {
                        children.push(child.clone());
                    }
                    if let Some(sub) = &self.key.subagent_id
                        && get(child, "id") == sub.as_str()
                    {
                        self.child_refresh = get(child, "nativeRefresh").clone();
                    }
                }
            } else if get(p, "parentAgentId") == id && kind == "remove" {
                let id = str_of(&p["subagentId"]);
                if let Some(load) = &mut self.subagent_load {
                    load.changed.insert(id.to_owned());
                }
                if let Some(index) = self.subagents.iter().position(|s| s["id"] == id) {
                    Rc::make_mut(&mut self.subagents).remove(index);
                }
            }
            if let Some(sub) = self.key.subagent_id.as_deref()
                && get(p, "parentAgentId") == id
                && get(p, "subagentId") == sub
                && kind == "timeline"
            {
                self.live_row(p, p);
            }
            self.notify();
            return;
        }
        if get(p, "agentId") != id && get(get(p, "agent"), "id") != id {
            return;
        }
        if ty == "agent.timeline.replacement" {
            // A stale cursor returns a reset tail. A same-epoch invalidation
            // (subscriber lag) must instead walk every missing page.
            self.gap_pending = true;
            return;
        }
        if ty == "agent_stream" && !self.is_subagent() {
            self.live(p, get(p, "event"));
        }
        if ty == "agent_permission_request" {
            let request = get(p, "request").clone();
            let key = pending_permission_key(&request);
            let permissions = Rc::make_mut(&mut self.permissions);
            if let Some(slot) = permissions.iter_mut().find(|(k, _)| *k == key) {
                slot.1 = request;
            } else {
                permissions.push((key, request));
            }
        }
        if ty == "agent_permission_resolved" {
            // session-context.tsx: the resolution removes the pending request.
            let request_id = get(p, "requestId");
            let as_key = value_key(request_id);
            if let Some(index) = self
                .permissions
                .iter()
                .position(|(k, _)| *k == as_key)
                .or_else(|| {
                    self.permissions
                        .iter()
                        .position(|(_, v)| get(v, "id") == request_id)
                })
            {
                Rc::make_mut(&mut self.permissions).remove(index);
            }
        }
        if get(p, "agent").is_object() {
            self.set_agent(get(p, "agent").clone());
        }
        if ty == "agent_status" && get(p, "info").is_object() {
            self.set_agent(get(p, "info").clone());
        }
        self.notify();
    }

    /// A live agent snapshot is authoritative for its activity and pending
    /// permissions. A preparing/failed provider has neither, and a
    /// last-persisted observation cannot revoke or grant what live events reported.
    fn set_agent(&mut self, mut value: Value) {
        if self.snapshot_source == SnapshotSource::Live
            && value["snapshotAvailability"] == "last_persisted"
            && !value["preparation"].is_object()
        {
            return;
        }
        if let Some(Value::Array(rows)) = value
            .as_object_mut()
            .and_then(|object| object.remove("backgroundWorkHistory"))
        {
            self.job_history = Rc::new(rows);
        } else if !self.job_history.is_empty()
            && int_of(&value["backgroundWorkSummary"]["recent"]) == 0
        {
            self.job_history = Rc::default();
        }
        self.agent = Arc::new(value);
        if get(&self.agent, "preparation").is_object() {
            self.permissions = Rc::default();
            self.live_refresh_done = false;
            self.snapshot_source = SnapshotSource::Unknown;
            return;
        }
        if get(&self.agent, "snapshotAvailability") == "last_persisted" {
            self.snapshot_source = SnapshotSource::Persisted;
            return;
        }
        self.snapshot_source = SnapshotSource::Live;
        let active = get(&self.agent, "activeTurn");
        if let Some(turn_id) = active.get("turnId").and_then(Value::as_str) {
            let known = self.turns.get(turn_id).map(|t| get(t, "startedAt").clone());
            let mut record = json!({"type": "turn_started"});
            for (k, v) in map(active) {
                record[k] = v.clone();
            }
            // turn-liveness.ts openTurn: the same turn keeps its first start.
            if let Some(known) = known.filter(|k| !k.is_null()) {
                record["startedAt"] = known;
            }
            // Every agent update repeats the open turn; only a change copies the map.
            if self.turns.get(turn_id) != Some(&record) {
                Rc::make_mut(&mut self.turns).insert(turn_id.to_owned(), record);
            }
        }
        self.permissions = Rc::new(
            list(get(&self.agent, "pendingPermissions"))
                .iter()
                .map(|p| (pending_permission_key(p), p.clone()))
                .collect(),
        );
    }

    /// Sequence both parent and child rows before materializing their items.
    fn live_row(&mut self, payload: &Value, event: &Value) {
        let row = |position: i64| {
            json!({
                "item": get(event, "item"),
                "provider": get(event, "provider"),
                "turnId": get(event, "turnId"),
                "timestamp": get(payload, "timestamp"),
                "seqStart": position,
                "seqEnd": position,
                "sourceSeqRanges": [{"startSeq": position, "endSeq": position}],
            })
        };
        let (Some(seq), Some(event_epoch)) = (payload["seq"].as_i64(), payload["epoch"].as_str())
        else {
            // Unsequenced (legacy) delivery applies without moving cursors.
            let mut r = row(self.end_cursor.as_ref().map_or(0, |c| c.seq));
            r["sourceSeqRanges"] = json!([]);
            self.rows.push_back(Rc::new(r));
            return;
        };
        if !self.synced {
            // No authoritative baseline yet: a live overlay the first page replaces.
            self.rows.push_back(Rc::new(row(seq)));
            return;
        }
        // A buffered event from the prior epoch can arrive after a reset
        // page. Only history can establish which epoch is current.
        if self
            .epoch
            .as_deref()
            .is_some_and(|epoch| epoch != event_epoch)
        {
            self.gap_pending = true;
            return;
        }
        let end = self.end_cursor.as_ref().map_or(0, |cursor| cursor.seq);
        if seq <= end {
            return;
        }
        if seq > end + 1 {
            self.gap_pending = true;
            return;
        }
        if self.end_cursor.is_none() {
            self.epoch = Some(event_epoch.to_owned());
            self.start_cursor = Some(Cursor {
                epoch: event_epoch.to_owned(),
                seq,
            });
        }
        self.rows.push_back(Rc::new(row(seq)));
        self.end_cursor = Some(Cursor {
            epoch: event_epoch.to_owned(),
            seq,
        });
    }

    fn live(&mut self, payload: &Value, event: &Value) {
        let ty = str_of(get(event, "type"));
        if ty == "timeline" {
            self.live_row(payload, event);
        } else if ty == "turn_started" {
            // A buffered start can predate the page's terminal snapshot.
            if event["turnId"].is_string() && self.agent["lastTurnId"] == event["turnId"] {
                return;
            }
            let turn_id = get(event, "turnId").as_str().map(str::to_owned);
            let active = get(&self.agent, "activeTurn").clone();
            let running = self.running(false);
            let same_turn = running
                && match &turn_id {
                    Some(id) => get(&active, "turnId") == id.as_str(),
                    None => get(&active, "turnId").is_null(),
                };
            let started_at = if same_turn && !get(&active, "startedAt").is_null() {
                get(&active, "startedAt").clone()
            } else {
                get(payload, "timestamp").clone()
            };
            if let Some(obj) = Arc::make_mut(&mut self.agent).as_object_mut() {
                obj.remove("snapshotAvailability");
                obj.insert("status".into(), json!("running"));
                if !same_turn || !active.is_object() {
                    obj.insert(
                        "activeTurn".into(),
                        json!({"turnId": turn_id, "startedAt": started_at}),
                    );
                }
            }
            if let Some(turn_id) = turn_id {
                let first = self
                    .turns
                    .get(&turn_id)
                    .map(|t| get(t, "startedAt").clone())
                    .filter(|v| !v.is_null())
                    .unwrap_or(started_at);
                let mut record = event.clone();
                record["startedAt"] = first;
                Rc::make_mut(&mut self.turns).insert(turn_id, record);
            }
        } else if ty == "turn_waiting" {
            if self.agent["activeTurn"].is_object()
                && self.agent["activeTurn"]["turnId"] == event["turnId"]
            {
                Arc::make_mut(&mut self.agent)["activeTurn"]["waitingFor"] =
                    event["waitingFor"].clone();
            }
        } else if matches!(ty, "turn_completed" | "turn_canceled" | "turn_failed") {
            // An identified terminal never closes a different identified turn.
            let turn_id = get(event, "turnId");
            let active_id = get(get(&self.agent, "activeTurn"), "turnId");
            if turn_id.is_string()
                && psess_protocol::helpers::stop_turn_id(&self.agent)
                    .is_some_and(|current| turn_id != current)
                && (active_id.is_string() || !self.running(false))
            {
                return;
            }
            self.ended_create_handoff = true;
            self.fold.release_snapshots();
            if let Some(obj) = Arc::make_mut(&mut self.agent).as_object_mut() {
                obj.insert(
                    "status".into(),
                    json!(if ty == "turn_failed" { "error" } else { "idle" }),
                );
                obj.insert("activeTurn".into(), Value::Null);
                if turn_id.is_string() {
                    obj.insert("lastTurnId".into(), turn_id.clone());
                }
                if !get(event, "usage").is_null() {
                    obj.insert("lastUsage".into(), get(event, "usage").clone());
                }
            }
        }
    }

    // ── projection ──────────────────────────────────────────────────────

    pub(crate) fn projection_pending(&self) -> bool {
        self.projection_pending
    }

    /// Fold new pages and live rows, preserving the retained projection unless
    /// authoritative coverage or a cross-page dependency requires replay.
    pub fn project(&mut self) {
        self.projection_pending = false;
        if self.fold.consumed > self.rows.len() {
            self.fold.reset();
        }
        let changed = self.fold.consumed < self.rows.len()
            || (self.rows.is_empty() && !self.timeline.is_empty());
        if changed {
            let prepended = std::mem::take(&mut self.prepended);
            let mut refold = self.fold.consumed == 0;
            if !refold && prepended > 0 {
                let mut prefix = TimelineFold::default();
                for row in self.rows.range(..prepended) {
                    prefix.add(&self.key.host_id, &self.key.agent_id, row);
                }
                prefix.consumed = prepended;
                refold = !self.fold.prepend(prefix, &self.timeline);
            } else if !refold {
                self.fold.resume(&mut self.timeline);
            }
            for row in self.rows.range(self.fold.consumed..) {
                self.fold.add(&self.key.host_id, &self.key.agent_id, row);
            }
            self.fold.consumed = self.rows.len();
            if refold && !self.timeline.is_empty() {
                self.keep_unchanged();
            }
            if let Some(todo) = self.fold.latest_todo()
                && self
                    .tasks
                    .as_ref()
                    .is_none_or(|current| int_of(&todo["seqEnd"]) >= int_of(&current["seqEnd"]))
            {
                self.tasks = Some(todo.clone());
            }
        }
        // Finishing a paged catch-up can lift the last hold without adding a row.
        if self.trim_history(!changed) || changed {
            self.timeline = self.fold.publish(&mut self.timeline_shape);
        }
        if self.turns.len() > self.rows.len() + RETAINED_ENTRIES {
            // A turn can end without ever emitting a timeline item.
            self.prune_turns();
        }
        self.notify();
    }

    /// A view reads history older than the newest rows, or has something open
    /// that refers to one of them: nothing is cut back until it lets go.
    pub fn hold_history(&mut self, held: bool) {
        let released = self.history_held && !held;
        self.history_held = held;
        // An idle conversation might never get another event after a jump to latest.
        if released && self.fold.consumed == self.rows.len() && self.trim_history(true) {
            self.timeline = self.fold.publish(&mut self.timeline_shape);
            self.notify();
        }
    }

    /// The oldest retained response can still need the start of its turn even
    /// when its prompt is beyond the cut. The active turn may not have a row yet.
    fn prune_turns(&mut self) {
        if self.turns.is_empty() {
            return;
        }
        let active = self.agent["activeTurn"]["turnId"].as_str();
        let retained: HashSet<_> = self
            .rows
            .iter()
            .filter_map(|row| row["turnId"].as_str())
            .collect();
        let keep = |id: &str| Some(id) == active || retained.contains(id);
        if let Some(turns) = Rc::get_mut(&mut self.turns) {
            turns.retain(|id, _| keep(id));
            turns.shrink_to(TRIM_ENTRIES);
        } else {
            // A displayed snapshot owns the old map. Copy only surviving starts.
            self.turns = Rc::new(
                self.turns
                    .iter()
                    .filter(|(id, _)| keep(id))
                    .map(|(id, turn)| (id.clone(), turn.clone()))
                    .collect(),
            );
        }
    }

    /// Cuts the retained history back to about its newest [RETAINED_ENTRIES] entries
    /// once it holds [TRIM_ENTRIES], leaving the conversation as a fresh open would:
    /// the newest rows, with the rest one `before` page away. The cut falls where no
    /// dropped entry reaches a sequence the kept ones cover, and never past a tool
    /// call the running turn may still update.
    fn trim_history(&mut self, published: bool) -> bool {
        let entries = if published {
            self.timeline.as_ref()
        } else {
            &self.fold.entries
        };
        let count = entries.len();
        if count < self.trim_at
            || self.history_held
            || !self.synced
            || self.active.is_some()
            || !self.queue.is_empty()
            || !self.buffer.is_empty()
            || self.end_cursor.is_none()
        {
            return false;
        }
        let Some(epoch) = self.epoch.clone() else {
            return false;
        };
        // Checked again only once as many entries as a cut keeps have arrived.
        self.trim_at = count + RETAINED_ENTRIES;
        let mut latest = count - RETAINED_ENTRIES;
        if self.running(false)
            && let Some(open) = entries[..latest].iter().position(|entry| {
                let item = get(entry, "item");
                get(item, "type") == "tool_call" && get(item, "status") == "running"
            })
        {
            latest = open;
        }
        // The lowest sequence each suffix of the entries starts at.
        let mut kept_from = vec![i64::MAX; count + 1];
        for (index, entry) in entries.iter().enumerate().rev() {
            let Some(start) = get(entry, "seqStart").as_i64() else {
                return false;
            };
            kept_from[index] = kept_from[index + 1].min(start);
        }
        let mut dropped_to = i64::MIN;
        let mut cut = None;
        for index in 1..=latest {
            dropped_to = dropped_to.max(int_of(get(&entries[index - 1], "seqEnd")));
            if dropped_to < kept_from[index] {
                cut = Some(index);
            }
        }
        let Some(cut) = cut else {
            return false;
        };
        let start = kept_from[cut];
        self.rows
            .retain(|row| int_of(get(row, "seqStart")) >= start);
        self.rows.shrink_to(self.rows.len().saturating_mul(2));
        self.fold.drop_front(
            cut,
            self.rows.len(),
            published.then_some(&mut self.timeline),
        );
        self.prune_turns();
        self.start_cursor = Some(Cursor { epoch, seq: start });
        self.has_older = true;
        self.trim_at = TRIM_ENTRIES;
        true
    }

    fn keep_unchanged(&mut self) {
        let previous: HashMap<i64, _> = self
            .timeline
            .iter()
            .filter(|entry| is_int(get(entry, "seqStart")))
            .map(|entry| (int_of(get(entry, "seqStart")), entry))
            .collect();
        for entry in self.fold.entries.iter_mut() {
            if let Some(&old) = previous.get(&int_of(get(entry, "seqStart")))
                && !Rc::ptr_eq(old, entry)
                && get(old, "seqEnd") == get(entry, "seqEnd")
                && **old == **entry
            {
                *entry = old.clone();
            }
        }
    }

    // ── responses for agent-scoped actions ──────────────────────────────

    pub(super) fn on_action(
        &mut self,
        kind: ActionKind,
        result: Result<Value, CoreError>,
        replies: &RefCell<Vec<Completion>>,
    ) {
        if let Ok(body) = &result
            && let Some(message) = non_empty_str(get(get(body, "notice"), "message"))
        {
            self.notice = Some(message.to_owned());
            self.notify();
        }
        replies.borrow_mut().push(Completion { kind, result });
    }

    fn cancel_loads(&mut self, io: &mut Io) {
        let active = self.active.take().map(|load| {
            if let Some(id) = load.request {
                io.requests.remove(&id);
                io.core.cancel_request(&id);
            }
            load.op
        });
        for op in active.into_iter().chain(self.queue.drain(..)) {
            if let LoadOp::Older {
                reveal: Some(reveal),
            } = op
            {
                reveal.finish(false);
            }
        }
        self.loading = false;
    }

    /// Closing the chat ends the obligation; the store releases membership.
    pub fn dispose(&mut self, io: &mut Io) {
        self.disposed = true;
        self.cancel_loads(io);
        self.cancel_subagent_load(io);
        self.generation += 1;
        self.membership_generation += 1;
        self.catch_up_generation += 1;
        io.stop_timer(self.membership_retry);
        io.stop_timer(self.catch_up_retry);
        io.stop_timer(self.hidden_timer);
        // Releasing the observation ends the selective-delivery demand.
        if let Some(id) = self.observation.take() {
            io.core.cancel_request(&id);
        }
    }

    /// The items of the newest task list the conversation showed.
    pub fn latest_tasks(&self) -> &[Value] {
        self.tasks
            .as_deref()
            .map(|entry| list(get(get(entry, "item"), "items")))
            .unwrap_or_default()
    }

    pub fn dismiss_notice(&mut self) {
        self.notice = None;
        self.notify();
    }

    pub fn touch(&mut self) {
        self.notify();
    }
}

fn value_key(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn log_sync_failure(key: &SessionKey, message: &str) {
    makepad_widgets::log!(
        "[ChatSession {}] timeline synchronization failed: {}",
        key.agent_id,
        message
    );
}

#[cfg(test)]
mod timer_ownership_tests {
    use super::*;

    #[test]
    fn hidden_subscription_grace_waits_for_last_visible_view() {
        let mut visibility = SubscriptionVisibility::new();
        let mut views = [false, false];
        let update = |state: &mut SubscriptionVisibility, views: &[bool]| {
            state.update(views.iter().any(|visible| *visible))
        };
        assert_eq!(update(&mut visibility, &views), VisibilityChange::None);
        views[0] = true;
        assert_eq!(update(&mut visibility, &views), VisibilityChange::Resume);
        views[1] = true;
        views[0] = false;
        assert_eq!(update(&mut visibility, &views), VisibilityChange::None);
        assert!(!visibility.expire());
        views[1] = false;
        assert_eq!(update(&mut visibility, &views), VisibilityChange::Grace);
        assert_eq!(update(&mut visibility, &views), VisibilityChange::None);
        views[0] = true;
        assert_eq!(update(&mut visibility, &views), VisibilityChange::None);
        assert!(
            !visibility.expire(),
            "returning before grace cancels suspension"
        );
        views[0] = false;
        assert_eq!(update(&mut visibility, &views), VisibilityChange::Grace);
        assert!(visibility.expire());
        assert!(!visibility.expire(), "suspension happens only once");
        views[1] = true;
        assert_eq!(update(&mut visibility, &views), VisibilityChange::Resume);
        assert_eq!(update(&mut visibility, &views), VisibilityChange::None);
    }
}

#[cfg(test)]
mod provider_subagent_removal_tests {
    use super::*;

    #[test]
    fn provider_child_turn_is_independent_of_parent_and_siblings() {
        let mut session = ChatSession::new(
            SessionKey {
                host_id: "host".into(),
                agent_id: "parent".into(),
                subagent_id: Some("a".into()),
            },
            true,
        );
        session.subagents = Rc::new(vec![
            json!({"id":"a","status":"running"}),
            json!({"id":"b","status":"running"}),
        ]);
        assert!(session.running(false));
        session.apply_event_inner(&json!({"type":"agent.provider_subagents.update",
            "payload":{"parentAgentId":"parent","subagentId":"a","kind":"timeline",
            "turnId":"child-turn","item":{"type":"assistant_message","text":"working"}}}));
        session.project();
        assert_eq!(session.timeline[0]["turnId"], "child-turn");
        session.set_agent(json!({"status":"running","activeTurn":{"turnId":"parent-turn"}}));
        for (status, expected) in [("completed", false), ("running", true), ("failed", false)] {
            session.apply_event_inner(&json!({"type":"agent.provider_subagents.update",
                "payload":{"kind":"upsert","subagent":{"parentAgentId":"parent",
                "id":"a","status":status}}}));
            assert_eq!(session.running(false), expected);
        }
    }

    /// Deleted provider children leave the session's list from the delete
    /// response and from the daemon's `remove` update alike; others stay.
    #[test]
    fn deleted_provider_subagents_leave_the_list() {
        let key = SessionKey {
            host_id: "host".into(),
            agent_id: "parent".into(),
            subagent_id: None,
        };
        let mut session = ChatSession::new(key, true);
        session.subagents = Rc::new(
            ["a", "b", "c"]
                .iter()
                .map(|id| json!({"id": id, "parentAgentId": "parent", "status": "completed"}))
                .collect(),
        );
        let version = session.version;
        session.drop_subagents(&["a".to_owned()]);
        assert!(session.version > version);
        session.apply_event_inner(&json!({"type": "agent.provider_subagents.update",
            "payload": {"kind": "remove", "parentAgentId": "parent", "subagentId": "b"}}));
        let ids: Vec<&str> = session
            .subagents
            .iter()
            .map(|s| str_of(get(s, "id")))
            .collect();
        assert_eq!(ids, ["c"]);
        let version = session.version;
        session.drop_subagents(&["a".to_owned()]);
        assert_eq!(
            session.version, version,
            "an already dropped child is a no-op"
        );
    }
}

#[cfg(test)]
mod replica_tests {
    use super::*;
    use psess_gui_core::{CoreConfig, GuiCore};
    use std::sync::Arc;

    fn with_io(test: impl FnOnce(&mut Io)) {
        let dir = std::env::temp_dir().join(format!("psess-replicas-{}", uuid::Uuid::new_v4()));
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
        test(&mut Io {
            cx: &mut Cx::new(Box::new(|_, _| {})),
            core: &core.handle(),
            server_info: &Value::Null,
            requests: &mut HashMap::new(),
            timer_sessions: &mut HashMap::new(),
            replies: Weak::new(),
            effects: &mut Vec::new(),
            create_handoff: false,
        });
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deferred_tool_detail_rejects_cross_track_and_stale_replies_and_cancels_closed_calls() {
        use super::super::tool_detail::{Body, Failure, ToolDetails};

        with_io(|io| {
            let key = SessionKey {
                host_id: "host".into(),
                agent_id: "parent".into(),
                subagent_id: Some("a".into()),
            };
            let mut session = ChatSession::new(key.clone(), true);
            session.epoch = Some("e".into());
            let mut cache = ToolDetails::default();
            let mut source = json!({
                "seqStart":3, "seqEnd":7,
                "item":{"type":"tool_call","callId":"id","metadata":{"toolDetailDeferred":true}}
            });
            let mut result = json!({
                "agentId":"parent","subagentId":"a","epoch":"e","seq":7,"callId":"id",
                "item":{"type":"tool_call","callId":"id","detail":{"type":"read","content":"private"}}
            });
            let request = |cache: &mut ToolDetails, session: &mut ChatSession, io: &mut Io| {
                let count = cache.sweep(true, |_| true, |_| {}, |_| unreachable!());
                cache.pump(count, session, io, Some("e")).unwrap();
                let (id, route) = io.requests.drain().next().unwrap();
                io.core.cancel_request(&id);
                let Pending::Action {
                    kind: ActionKind::ToolDetail { token },
                    ..
                } = route.pending
                else {
                    panic!("expected detail request");
                };
                token
            };
            cache.open(&source, "row", true);
            assert_eq!(
                cache.pump(1, &mut session, io, Some("e")),
                Err(Failure::Unsupported)
            );
            let info = json!({"features":{"lazyToolDetails":true}});
            let mut local = Io {
                cx: io.cx,
                core: io.core,
                server_info: &info,
                requests: io.requests,
                timer_sessions: io.timer_sessions,
                replies: Weak::new(),
                effects: io.effects,
                create_handoff: false,
            };
            cache.open(&source, "row", true);
            let first = request(&mut cache, &mut session, &mut local);
            assert_eq!(cache.sweep(true, |_| true, |_| {}, |_| unreachable!()), 0);
            let mut wrong = result.clone();
            wrong["subagentId"] = json!("sibling");
            cache.complete(first, &key, Some("e"), Some(wrong));
            assert!(matches!(cache.body(&source), Body::Failed(_, _)));
            assert_eq!(cache.retry(first), Some("row"));
            let retry = request(&mut cache, &mut session, &mut local);
            let mut canceled = false;
            cache.sweep(false, |_| true, |_| {}, |_| canceled = true);
            assert!(canceled);
            cache.open(&source, "row", false);
            let next = request(&mut cache, &mut session, &mut local);
            assert!(
                cache
                    .complete(retry, &key, Some("e"), Some(result.clone()))
                    .is_none()
            );
            assert!(matches!(cache.body(&source), Body::Loading));
            cache.complete(next, &key, Some("e"), Some(result.clone()));
            assert!(matches!(cache.body(&source), Body::Ready(entry)
                if entry["item"]["detail"]["content"] == "private"));
            assert!(source["item"]["detail"].is_null());
            source["seqEnd"] = json!(8);
            assert!(matches!(cache.body(&source), Body::Loading));
            cache.begin_row("row");
            cache.open(&source, "row", false);
            let current = request(&mut cache, &mut session, &mut local);
            result["seq"] = json!(8);
            cache.complete(current, &key, Some("new"), Some(result));
            assert!(matches!(cache.body(&source), Body::Failed(_, _)));
        });
    }

    #[test]
    fn slow_child_list_cannot_reopen_a_finished_turn_or_restore_removed_children() {
        with_io(|io| {
            let mut session = ChatSession::new(
                SessionKey {
                    host_id: "host".into(),
                    agent_id: "parent".into(),
                    subagent_id: Some("a".into()),
                },
                true,
            );
            let info = json!({"features":{"providerSubagents":true}});
            let mut local = Io {
                cx: io.cx,
                core: io.core,
                server_info: &info,
                requests: io.requests,
                timer_sessions: io.timer_sessions,
                replies: Weak::new(),
                effects: io.effects,
                create_handoff: false,
            };
            session.refresh_subagents(&mut local);
            let stale = session.subagent_load.as_ref().unwrap().request.clone();
            session.refresh_subagents(&mut local);
            let current = session.subagent_load.as_ref().unwrap().request.clone();
            assert!(
                session
                    .on_subagents(&stale, Ok(json!({"subagents":[]})))
                    .is_none()
            );
            assert!(session.child_status_pending());
            for (id, status) in [("a", "completed"), ("b", "running")] {
                session.apply_event_inner(&json!({"type":"agent.provider_subagents.update",
                    "payload":{"kind":"upsert","subagent":{"parentAgentId":"parent","id":id,"status":status,
                        "parentSubagentId":(id == "b").then_some("a")}}}));
            }
            assert!(!session.child_status_pending());
            session.apply_event_inner(&json!({"type":"agent.provider_subagents.update",
                "payload":{"kind":"remove","parentAgentId":"parent","subagentId":"c"}}));
            session.drop_subagents(&["d".into()]);
            let list = session
                .on_subagents(
                    &current,
                    Ok(json!({"subagents":[
                        {"id":"a","status":"running"}, {"id":"b","parentSubagentId":"a","status":"completed"},
                        {"id":"c","parentSubagentId":"a","status":"completed"}, {"id":"d","parentSubagentId":"a","status":"completed"},
                        {"id":"e","parentSubagentId":"a","status":"failed"}, {"id":"sibling","status":"running"}
                    ]})),
                )
                .unwrap();
            assert!(!session.running(false));
            let statuses: HashMap<_, _> = list
                .iter()
                .map(|child| (str_of(&child["id"]), str_of(&child["status"])))
                .collect();
            assert_eq!(
                statuses,
                HashMap::from([("a", "completed"), ("b", "running"), ("e", "failed")])
            );
        });
    }

    #[test]
    fn child_fetch_stops_when_hidden_and_reopens_at_the_last_accepted_page() {
        with_io(|io| {
            let mut child = ChatSession::new(
                SessionKey {
                    host_id: "host".into(),
                    agent_id: "parent".into(),
                    subagent_id: Some("a".into()),
                },
                false,
            );
            child.connection_changed(io, true);
            assert!(io.requests.is_empty());
            child.set_visible(io, true);
            acknowledge(&mut child, io);
            page(
                &mut child,
                io,
                "tail",
                json!({
                    "epoch":"e", "hasOlder":true, "rows":[{"seq":71,"item":{"type":"assistant_message","text":"recent"}}]
                }),
            );
            child.older(io);
            let pending = child.active.as_ref().unwrap().request.clone().unwrap();
            child.set_visible(io, false);
            assert!(!io.requests.contains_key(&pending));
            assert!(child.observation.is_none());
            let event = json!({"type":"agent.provider_subagents.update","payload":{
                "kind":"timeline","parentAgentId":"parent","subagentId":"a","seq":72,"epoch":"e",
                "item":{"type":"assistant_message","text":"hidden"}}});
            child.on_event(io, &event);
            assert_eq!(child.end_cursor.as_ref().unwrap().seq, 71);
            child.set_visible(io, true);
            acknowledge(&mut child, io);
            page(
                &mut child,
                io,
                "after",
                json!({"epoch":"e","rows":[
                    {"seq":72,"item":{"type":"assistant_message","text":"resumed"}}
                ]}),
            );
            assert_eq!(child.rows.back().unwrap()["item"]["text"], "resumed");
            assert_eq!(child.rows.len(), 2);
            child.enter_background(io);
            assert!(io.requests.is_empty());
        });
    }

    fn subscribe(io: &mut Io) -> ChatSession {
        let key = SessionKey {
            host_id: "host".into(),
            agent_id: "parent".into(),
            subagent_id: None,
        };
        let mut session = ChatSession::new(key, true);
        session.set_visible(io, true);
        session
    }

    fn open(io: &mut Io) -> ChatSession {
        let mut session = subscribe(io);
        acknowledge(&mut session, io);
        session
    }

    fn acknowledge(session: &mut ChatSession, io: &mut Io) {
        let id = session.observation.clone().unwrap();
        let Pending::Membership { generation } = io.requests.remove(&id).unwrap().pending else {
            panic!("expected subscription");
        };
        session.on_membership_response(io, &id, generation, Ok(json!({"agentIds":["parent"]})));
    }

    fn page(session: &mut ChatSession, io: &mut Io, expected: &str, body: Value) {
        fetch_result(session, io, expected, Ok(body));
    }

    fn fetch_result(
        session: &mut ChatSession,
        io: &mut Io,
        expected: &str,
        result: Result<Value, CoreError>,
    ) {
        let id = session.active.as_ref().unwrap().request.clone().unwrap();
        let Pending::Fetch {
            direction,
            force_replace,
            generation,
        } = io.requests.remove(&id).unwrap().pending
        else {
            panic!("expected timeline fetch");
        };
        assert_eq!(direction, expected);
        session.on_fetch(io, &id, direction, force_replace, generation, result);
    }

    fn row(seq: i64, text: &str) -> Value {
        json!({"type":"agent_stream","payload":{
            "agentId":"parent","seq":seq,"epoch":"e",
            "event":{"type":"timeline","turnId":"run","provider":"omp",
                "item":{"type":"assistant_message","text":text}}
        }})
    }

    fn update(agent: Value) -> Value {
        json!({"type":"agent_update","payload":{"kind":"upsert","agent":agent}})
    }

    #[test]
    fn missing_omp_history_keeps_the_replica_until_manual_retry_or_reconnect() {
        with_io(|io| {
            let mut session = open(io);
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","agent":{"id":"parent","status":"idle"},"entries":[
                    {"seqStart":1,"item":{"type":"user_message","clientMessageId":"m","text":"keep"}}
                ]}),
            );
            let fail = |session: &mut ChatSession, io: &mut Io, message: &str| {
                let error = psess_gui_core::response_error(
                    &json!({"error":message}),
                    "fetch_agent_timeline_request",
                )
                .unwrap();
                fetch_result(session, io, "after", Err(error));
                assert_eq!(session.sync_status(), SyncStatus::Error);
                assert_eq!(session.timeline[0]["item"]["text"], "keep");
                assert!(!session.execution_authorized(false));
                assert!(io.timer_sessions.is_empty());
                assert!(io.requests.is_empty());
            };
            session.resume_foreground(io);
            session.resume_foreground(io);
            fail(
                &mut session,
                io,
                "OMP_HISTORY_UNAVAILABLE: session file missing",
            );
            session.recover_delivery_gap(io);
            session.resume_foreground(io);
            session.set_visible(io, false);
            assert!(session.visibility.expire());
            session.suspend_membership(io);
            session.set_visible(io, true);
            acknowledge(&mut session, io);
            assert!(io.requests.is_empty());
            assert_eq!(session.sync_status(), SyncStatus::Error);

            session.retry_sync(io);
            session.retry_sync(io);
            assert_eq!(session.sync_status(), SyncStatus::Retrying);
            fail(
                &mut session,
                io,
                "JSONL process exited: Ok(1)\nError: Session abc not found",
            );
            assert!(session.history_unavailable());
            session.connection_changed(io, false);
            session.connection_changed(io, true);
            let restored = json!({"type":"subscription.restored",
                "payload":{"observationId":session.observation}});
            session.on_subscription_event(io, &restored);
            session.on_subscription_event(io, &restored);
            session.on_event(io, &row(2, "answer"));
            page(
                &mut session,
                io,
                "after",
                json!({"epoch":"e","agent":{"id":"parent","status":"idle"},"entries":[
                    {"seqStart":2,"item":{"type":"assistant_message","text":"answer"}}
                ]}),
            );
            assert_eq!(session.sync_status(), SyncStatus::Ready);
            assert!(session.execution_authorized(false));
            assert_eq!(session.timeline.len(), 2);
            assert_eq!(session.timeline[0]["item"]["clientMessageId"], "m");
            assert_eq!(session.timeline[1]["item"]["text"], "answer");
            assert!(io.requests.is_empty());
        });
    }

    #[test]
    fn saved_history_does_not_restart_a_missing_provider_on_wake() {
        with_io(|io| {
            let mut session = open(io);
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","historySource":"saved","entries":[
                    {"seqStart":1,"item":{"type":"user_message","text":"saved"}}
                ],"agent":{"id":"parent","preparation":{"status":"failed",
                    "error":"OMP_HISTORY_UNAVAILABLE: missing native file"}}}),
            );
            session.resume_foreground(io);
            session.recover_delivery_gap(io);
            assert_eq!(session.sync_status(), SyncStatus::Ready);
            assert_eq!(session.execution(), ExecutionStatus::Failed);
            assert_eq!(session.timeline[0]["item"]["text"], "saved");
            assert!(io.requests.is_empty());

            // Retry is already visible while the observation is reattaching.
            session.set_visible(io, false);
            assert!(session.visibility.expire());
            session.suspend_membership(io);
            session.set_visible(io, true);
            session.retry_preparation(io);
            assert!(session.preparation_retrying());
            acknowledge(&mut session, io);
            page(
                &mut session,
                io,
                "after",
                json!({"epoch":"e","historySource":"live","entries":[],
                    "agent":{"id":"parent","status":"idle"}}),
            );
            assert!(!session.preparation_retrying());
            assert!(session.execution_authorized(false));
            assert!(io.requests.is_empty());
        });
    }

    #[test]
    fn transient_provider_failure_backs_off_until_history_recovers() {
        with_io(|io| {
            let mut session = open(io);
            for delay in [1.0, 2.0, 4.0] {
                fetch_result(
                    &mut session,
                    io,
                    "tail",
                    Err(CoreError {
                        code: "DAEMON_RPC_ERROR".into(),
                        message: "JSONL process exited: Ok(1)\nModel not found".into(),
                        outcome_unknown: false,
                    }),
                );
                session.recover_delivery_gap(io);
                assert_eq!(session.catch_up_delay, Some(delay));
                assert!(io.requests.is_empty());
                let timer_id = session.catch_up_retry.0;
                assert_eq!(
                    io.timer_sessions.remove(&timer_id),
                    Some(session.key.clone())
                );
                let event = makepad_widgets::Event::Timer(makepad_widgets::event::TimerEvent {
                    timer_id,
                    time: None,
                });
                assert!(session.on_timer(io, &event));
            }
            page(&mut session, io, "tail", json!({"epoch":"e","entries":[]}));
            assert_eq!(session.sync_status(), SyncStatus::Ready);
            assert!(io.requests.is_empty());
            assert!(io.timer_sessions.is_empty());
        });
    }

    #[test]
    fn stalled_or_discontinuous_gap_pages_rebase_once_without_reviving_a_finished_turn() {
        with_io(|io| {
            for next in [1, 3] {
                let mut session = open(io);
                page(
                    &mut session,
                    io,
                    "tail",
                    json!({"epoch":"e","entries":[
                        {"seqStart":1,"item":{"type":"user_message","text":"question"}}
                    ]}),
                );
                session.recover_delivery_gap(io);
                page(
                    &mut session,
                    io,
                    "after",
                    json!({"epoch":"e","hasNewer":true,"endCursor":{"epoch":"e","seq":next},
                        "entries":[{"seqStart":next,"item":{"type":"assistant_message","text":"partial"}}]}),
                );
                assert_eq!(session.timeline[0]["item"]["text"], "question");
                session.on_event(
                    io,
                    &json!({"type":"agent_stream","payload":{
                        "agentId":"parent","event":{"type":"turn_started","turnId":"run"}
                    }}),
                );
                page(
                    &mut session,
                    io,
                    "tail",
                    json!({"epoch":"e","agent":{"id":"parent","status":"idle","lastTurnId":"run"},
                        "entries":[{"seqStart":1,"item":{"type":"user_message","text":"question"}},
                            {"seqStart":2,"item":{"type":"assistant_message","text":"complete"}}]}),
                );
                assert_eq!(session.timeline[1]["item"]["text"], "complete");
                assert_eq!(session.sync_status(), SyncStatus::Ready);
                assert!(!session.running(false));
                assert!(io.requests.is_empty());
            }
        });
    }

    #[test]
    fn joining_mid_turn_recovers_a_buffered_gap_and_matches_the_continuous_reader() {
        with_io(|io| {
            let mut desktop = open(io);
            let mut mobile = open(io);
            let running = json!({"id":"parent","status":"running",
                "activeTurn":{"turnId":"run","startedAt":"2026-12-10T00:00:00Z"},
                "updatedAt":"2026-12-10T00:00:01Z"});
            let initial = json!({"epoch":"e","agent":running,"entries":[
                {"seqStart":1,"turnId":"run","item":{"type":"user_message","text":"start"}},
                {"seqStart":2,"turnId":"run","item":{"type":"assistant_message","text":"hel"}}
            ]});
            page(&mut desktop, io, "tail", initial.clone());
            assert_eq!(desktop.turns["run"]["startedAt"], "2026-12-10T00:00:00Z");

            desktop.on_event(io, &row(3, "lo"));
            let steer = json!({"type":"user_message","clientMessageId":"m","text":"change"});
            let mut interjection = row(4, "");
            interjection["payload"]["event"]["item"] = steer.clone();
            desktop.on_event(io, &interjection);
            desktop.on_event(io, &row(5, "changed"));
            let stop = json!({"type":"agent_stream","payload":{"agentId":"parent",
                "event":{"type":"turn_canceled","turnId":"run","reason":"interrupted"}}});
            desktop.on_event(io, &stop);
            // The queue drain has a separate, slower subscription to the same parent.
            desktop.on_event(
                io,
                &json!({"type":"agent_stream","observations":["drain"],
                "payload":{"subscriptionId":"other","agentId":"parent",
                "event":{"type":"turn_started","turnId":"run"}}}),
            );
            desktop.project();
            assert!(!desktop.running(false));

            mobile.on_event(io, &row(5, "changed"));
            page(&mut mobile, io, "tail", initial);
            assert_eq!(mobile.sync_status(), SyncStatus::Pending);
            assert!(!mobile.ended_create_handoff);
            assert!(mobile.running(false));
            mobile.on_event(io, &stop);
            mobile.on_event(io, &update(running));
            mobile.on_event(io, &row(5, "changed"));
            page(
                &mut mobile,
                io,
                "after",
                json!({
                    "epoch":"e","agent":{"id":"parent","status":"idle","activeTurn":null,
                        "updatedAt":"2026-12-10T00:00:02Z"},
                    "startCursor":{"epoch":"e","seq":3},"endCursor":{"epoch":"e","seq":5},
                    "entries":[
                        {"seqStart":2,"seqEnd":3,"sourceSeqRanges":[{"startSeq":2,"endSeq":3}],
                         "turnId":"run","item":{"type":"assistant_message","text":"hello"}},
                        {"seqStart":4,"turnId":"run","item":steer},
                        {"seqStart":5,"turnId":"run","item":{"type":"assistant_message","text":"changed"}}
                    ]
                }),
            );
            for session in [&desktop, &mobile] {
                assert_eq!(session.sync_status(), SyncStatus::Ready);
                assert!(!session.running(false));
                assert_eq!(session.end_cursor.as_ref().unwrap().seq, 5);
                let shown: Vec<_> = session
                    .timeline
                    .iter()
                    .map(|entry| str_of(&entry["item"]["text"]))
                    .collect();
                assert_eq!(shown, ["start", "hello", "change", "changed"]);
            }
            assert!(io.requests.is_empty());
        });
    }

    #[test]
    fn timeline_job_updates_keep_output_but_never_a_superseded_stop_token() {
        with_io(|io| {
            let mut session = open(io);
            let mut agent = json!({"id":"parent","status":"idle","provider":"omp",
                "backgroundWorkSummary":{"running":1,"recent":1,"failed":0},
                "backgroundWorkHistory":[{"id":"first","output":"one"}],
                "liveProviderTasks":[{"token":"old"}]});
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","agent":agent,"entries":[]}),
            );
            agent
                .as_object_mut()
                .unwrap()
                .remove("backgroundWorkHistory");
            agent.as_object_mut().unwrap().remove("liveProviderTasks");
            agent["backgroundWorkSummary"]["running"] = json!(0);
            session.on_event(io, &update(agent.clone()));
            assert_eq!(session.job_history[0]["output"], "one");
            assert!(session.agent["liveProviderTasks"].is_null());
            agent["backgroundWorkHistory"] = json!([{"id":"next","output":"two"}]);
            session.on_event(io, &update(agent.clone()));
            assert_eq!(session.job_history[0]["output"], "two");
            agent
                .as_object_mut()
                .unwrap()
                .remove("backgroundWorkHistory");
            agent
                .as_object_mut()
                .unwrap()
                .remove("backgroundWorkSummary");
            session.on_event(io, &update(agent));
            assert!(session.job_history.is_empty());
        });
    }

    #[test]
    fn disconnect_retires_omp_session_controls_until_live_state_returns() {
        with_io(|io| {
            let mut session = open(io);
            let live = json!({"id":"parent","status":"idle","provider":"omp",
                "features":[{"id":"omp_plan_mode","value":true},{"id":"fast_mode","value":false}],
                "runtimeInfo":{"model":"p/m","extra":{"ompSession":{"computerActive":true},
                    "ompThinkingOptions":[{"id":"high"}],"ompPasteAutoFileThreshold":2000,"ompPaused":true}}});
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","agent":live,"entries":[]}),
            );
            session.connection_changed(io, false);
            assert_eq!(session.agent["runtimeInfo"]["extra"], json!({}));
            assert_eq!(
                session.agent["features"],
                json!([{"id":"fast_mode","value":false}])
            );
            session.connection_changed(io, true);
            session.on_event(io, &update(live));
            assert_eq!(session.agent["runtimeInfo"]["extra"]["ompPaused"], true);
            assert_eq!(
                session.agent["runtimeInfo"]["extra"]["ompPasteAutoFileThreshold"],
                2000
            );
            assert_eq!(session.agent["features"][0]["id"], "omp_plan_mode");
        });
    }

    #[test]
    fn returning_to_an_idle_chat_rechecks_a_contended_snapshot_without_new_messages() {
        with_io(|io| {
            let mut session = open(io);
            let ready = json!({"id":"parent","status":"idle"});
            page(
                &mut session,
                io,
                "tail",
                json!({
                    "epoch":"e","agent":ready,"entries":[
                        {"seqStart":1,"item":{"type":"user_message","text":"keep"}}
                    ]
                }),
            );
            session.enter_background(io);
            assert!(session.visibility.expire());
            session.suspend_membership(io);
            session.set_visible(io, true);
            acknowledge(&mut session, io);

            for delay in [1.0, 2.0] {
                page(
                    &mut session,
                    io,
                    "after",
                    json!({
                        "epoch":"e","historySource":"live","entries":[],
                        "agent":{"id":"parent","status":"idle","snapshotAvailability":"last_persisted"}
                    }),
                );
                assert!(!session.execution_authorized(false));
                assert_eq!(session.timeline[0]["item"]["text"], "keep");
                assert!(io.requests.is_empty());
                assert_eq!(session.catch_up_delay, Some(delay));
                let timer_id = session.catch_up_retry.0;
                assert_eq!(
                    io.timer_sessions.remove(&timer_id),
                    Some(session.key.clone())
                );
                let event = makepad_widgets::Event::Timer(makepad_widgets::event::TimerEvent {
                    timer_id,
                    time: None,
                });
                assert!(session.on_timer(io, &event));
            }

            page(
                &mut session,
                io,
                "after",
                json!({"epoch":"e","agent":ready,"entries":[]}),
            );
            assert!(session.execution_authorized(false));
            assert!(io.requests.is_empty() && io.timer_sessions.is_empty());
        });
    }

    #[test]
    fn snapshot_recheck_yields_to_live_state_preparation_and_suspension() {
        with_io(|io| {
            let mut session = open(io);
            let stored =
                json!({"id":"parent","status":"idle","snapshotAvailability":"last_persisted"});
            let live = json!({"id":"parent","status":"idle"});
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","agent":stored,"entries":[]}),
            );
            assert_eq!(io.timer_sessions.len(), 1);
            session.on_event(io, &update(live));
            session.on_event(io, &update(stored.clone()));
            assert!(session.execution_authorized(false));
            assert!(io.requests.is_empty() && io.timer_sessions.is_empty());

            session.on_event(
                io,
                &update(json!({"id":"parent","preparation":{"status":"preparing"}})),
            );
            assert!(!session.execution_authorized(false));
            assert!(io.timer_sessions.is_empty());
            session.on_event(io, &update(stored.clone()));
            assert_eq!(io.timer_sessions.len(), 1);
            session.on_event(
                io,
                &update(json!({"id":"parent","preparation":{"status":"failed","error":"stopped"}})),
            );
            assert_eq!(session.execution(), ExecutionStatus::Failed);
            assert!(io.requests.is_empty() && io.timer_sessions.is_empty());

            session.on_event(io, &update(stored));
            assert_eq!(io.timer_sessions.len(), 1);
            session.suspend_membership(io);
            assert!(io.requests.is_empty() && io.timer_sessions.is_empty());
        });
    }

    #[test]
    fn reconnect_replays_readiness_after_saved_history_and_ignores_the_prior_epoch() {
        with_io(|io| {
            let mut session = open(io);
            let running = json!({"id":"parent","status":"running","activeTurn":{"turnId":"run"}});
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","agent":running,"entries":[
                    {"seqStart":1,"item":{"type":"assistant_message","text":"old"}}
                ]}),
            );
            session.resume_foreground(io);
            session.on_event(io, &update(running));
            session.connection_changed(io, false);
            assert!(!session.execution_authorized(false));
            session.connection_changed(io, true);
            let restored = json!({"type":"subscription.restored",
                "payload":{"observationId":session.observation}});
            assert!(session.on_subscription_event(io, &restored));
            let ready = json!({"id":"parent","status":"idle","activeTurn":null});
            session.on_event(io, &update(ready.clone()));
            page(
                &mut session,
                io,
                "after",
                json!({"epoch":"e","historySource":"saved",
                "agent":{"id":"parent","preparation":{"status":"preparing"}},"entries":[]}),
            );
            assert_eq!(session.sync_status(), SyncStatus::Pending);
            assert_eq!(session.timeline[0]["item"]["text"], "old");

            session.on_event(io, &row(1, "obsolete"));
            page(
                &mut session,
                io,
                "after",
                json!({"epoch":"recovered","reset":true,
                "historySource":"live","agent":ready,"entries":[
                    {"seqStart":1,"item":{"type":"assistant_message","text":"recovered"}}
                ]}),
            );
            assert_eq!(session.timeline[0]["item"]["text"], "recovered");
            page(
                &mut session,
                io,
                "after",
                json!({"epoch":"recovered","entries":[]}),
            );
            assert_eq!(session.epoch.as_deref(), Some("recovered"));
            assert_eq!(session.sync_status(), SyncStatus::Ready);
            assert!(session.execution_authorized(false));
            assert!(!session.running(false));
            assert!(io.requests.is_empty());
        });
    }

    #[test]
    fn resume_beyond_a_restored_checkpoint_replaces_the_unreachable_suffix() {
        with_io(|io| {
            let mut session = open(io);
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","entries":[
                    {"seqStart":1,"seqEnd":8,"item":{"type":"assistant_message","text":"old suffix"}}
                ]}),
            );
            session.resume_foreground(io);
            page(
                &mut session,
                io,
                "after",
                json!({"epoch":"e","window":{"maxSeq":2},"entries":[]}),
            );
            assert_eq!(session.sync_status(), SyncStatus::Pending);
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","window":{"maxSeq":2},"entries":[
                    {"seqStart":1,"seqEnd":2,"turnId":"run","item":{"type":"assistant_message","text":"old"}}
                ]}),
            );
            session.on_event(io, &row(3, " new"));
            session.project();
            assert_eq!(session.timeline[0]["item"]["text"], "old new");
            assert_eq!(session.end_cursor.unwrap().seq, 3);
            assert!(io.requests.is_empty());
        });
    }

    #[test]
    fn disconnect_before_first_ack_does_not_wait_for_an_unrestorable_observation() {
        with_io(|io| {
            let mut session = subscribe(io);
            let initial = session.observation.clone().unwrap();
            let generation = session.membership_generation;
            session.connection_changed(io, false);
            session.connection_changed(io, true);
            session.on_membership_response(io, &initial, generation, Ok(json!({})));
            acknowledge(&mut session, io);
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","entries":[
                    {"seqStart":1,"item":{"type":"user_message","text":"connected"}}
                ]}),
            );
            assert_eq!(session.timeline[0]["item"]["text"], "connected");
            assert_eq!(session.sync_status(), SyncStatus::Ready);
            assert!(io.requests.is_empty());
        });
    }

    #[test]
    fn replacement_during_backward_paging_recovers_every_missing_page_once() {
        with_io(|io| {
            let mut session = open(io);
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","hasOlder":true,"entries":[
                    {"seqStart":2,"item":{"type":"assistant_message","text":"answer"}}
                ]}),
            );
            session.older(io);
            let replacement = json!({"type":"agent.timeline.replacement",
            "observations":[session.observation],"payload":{
                "agentId":"parent","subscriptionId":"timeline","epoch":"e"
            }});
            session.on_event(io, &replacement);
            session.on_event(io, &replacement);
            page(
                &mut session,
                io,
                "before",
                json!({"epoch":"e","entries":[
                    {"seqStart":1,"item":{"type":"user_message","text":"first"}}
                ]}),
            );
            assert_eq!(session.sync_status(), SyncStatus::Pending);
            page(
                &mut session,
                io,
                "after",
                json!({"epoch":"e","hasNewer":true,
                "endCursor":{"epoch":"e","seq":3},"entries":[
                    {"seqStart":3,"item":{"type":"user_message","text":"second"}}
                ]}),
            );
            session.project();
            assert_eq!(session.timeline[2]["item"]["text"], "second");
            assert!(session.has_newer);
            page(
                &mut session,
                io,
                "after",
                json!({"epoch":"e","entries":[
                    {"seqStart":4,"item":{"type":"assistant_message","text":"done"}}
                ]}),
            );
            assert_eq!(session.start_cursor.unwrap().seq, 1);
            assert_eq!(session.timeline[3]["item"]["text"], "done");
            assert!(!session.has_newer);
            assert!(io.requests.is_empty());
        });
    }

    #[test]
    fn home_switches_keep_one_viewer_then_release_and_catch_up_after_grace() {
        with_io(|io| {
            let mut session = open(io);
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","entries":[
                    {"seqStart":1,"item":{"type":"user_message","text":"first"}}
                ]}),
            );
            let original = session.observation.clone().unwrap();
            let tick = |timer: Timer| {
                makepad_widgets::Event::Timer(makepad_widgets::event::TimerEvent {
                    timer_id: timer.0,
                    time: None,
                })
            };
            for _ in 0..20 {
                session.enter_background(io);
                let stale = tick(session.hidden_timer);
                session.set_visible(io, true);
                assert!(!session.on_timer(io, &stale));
                assert_eq!(session.observation.as_ref(), Some(&original));
                assert!(io.timer_sessions.is_empty());
            }
            session.set_visible(io, false);
            let tab_grace = tick(session.hidden_timer);
            session.enter_background(io);
            assert!(!session.on_timer(io, &tab_grace));
            let home = session.hidden_timer;
            assert_eq!(io.timer_sessions.len(), 1);
            io.timer_sessions.remove(&home.0);
            assert!(session.on_timer(io, &tick(home)));
            assert!(session.observation.is_none());
            assert!(!session.wants(&row(2, "missed")));

            session.set_visible(io, true);
            session.resume_foreground(io);
            assert_ne!(session.observation.as_ref(), Some(&original));
            acknowledge(&mut session, io);
            page(
                &mut session,
                io,
                "after",
                json!({"epoch":"e","entries":[
                    {"seqStart":2,"item":{"type":"assistant_message","text":"missed"}}
                ]}),
            );
            assert_eq!(session.timeline[0]["item"]["text"], "first");
            assert_eq!(session.timeline[1]["item"]["text"], "missed");
            assert!(io.requests.is_empty());
        });
    }

    #[test]
    fn dismissed_search_stops_paging_without_abandoning_a_second_readers_jump() {
        with_io(|io| {
            let mut session = open(io);
            let batch = |seq| {
                json!({"epoch":"e","hasOlder":true,"entries":[
                    {"seqStart":seq,"seqEnd":seq,"item":{"type":"user_message","text":"prompt"}}
                ]})
            };
            page(&mut session, io, "tail", batch(100));
            let abandoned = session.reveal(io, 1);
            let other = session.reveal(io, 99);
            drop(abandoned);
            page(&mut session, io, "before", batch(99));
            assert_eq!(other.get(), Some(true));
            assert!(io.requests.is_empty());
            let active = session.reveal(io, 20);
            let queued = session.reveal(io, 4);
            session.connection_changed(io, false);
            assert_eq!((active.get(), queued.get()), (Some(false), Some(false)));
            assert_eq!(session.start_cursor.as_ref().unwrap().seq, 99);
            assert!(io.requests.is_empty());
        });
    }

    #[test]
    fn detached_reader_resumes_after_an_older_request_and_an_empty_baseline() {
        with_io(|io| {
            let mut session = open(io);
            session.set_visible(io, false);
            assert!(session.visibility.expire());
            session.suspend_membership(io);
            session.on_event(io, &row(1, "detached"));
            session.set_visible(io, true);
            acknowledge(&mut session, io);
            page(&mut session, io, "tail", json!({"epoch":"e","entries":[]}));
            assert!(session.timeline.is_empty());
            assert_eq!(session.sync_status(), SyncStatus::Pending);
            page(&mut session, io, "tail", json!({"epoch":"e","entries":[]}));
            session.on_event(io, &row(3, "end"));
            assert!(session.end_cursor.is_none());
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","entries":[
                    {"seqStart":1,"seqEnd":3,"item":{"type":"assistant_message","text":"full end"}}
                ]}),
            );
            assert_eq!(session.timeline[0]["item"]["text"], "full end");
            assert!(io.requests.is_empty());
        });
    }

    #[test]
    fn slow_fetch_recovers_overflow_from_history_without_losing_the_final_stop() {
        with_io(|io| {
            let mut session = open(io);
            let count = LIVE_BUFFER_LIMIT + 8;
            for seq in 1..=count {
                session.on_event(io, &row(seq as i64, "가"));
            }
            assert_eq!(session.buffer.len(), LIVE_BUFFER_LIMIT);
            session.on_event(
                io,
                &json!({"type":"agent_stream","payload":{
                    "agentId":"parent","event":{"type":"turn_canceled","turnId":"run"}
                }}),
            );
            page(
                &mut session,
                io,
                "tail",
                json!({"epoch":"e","entries":[],
                "agent":{"id":"parent","status":"running","activeTurn":{"turnId":"run"}}}),
            );
            assert!(!session.running(false));
            assert_eq!(session.sync_status(), SyncStatus::Pending);
            let full = "가".repeat(count);
            page(
                &mut session,
                io,
                "after",
                json!({"epoch":"e","entries":[
                    {"seqStart":1,"seqEnd":count,"item":{"type":"assistant_message","text":full}}
                ]}),
            );
            assert_eq!(session.timeline.len(), 1);
            assert_eq!(session.timeline[0]["item"]["text"], full);
            assert_eq!(session.sync_status(), SyncStatus::Ready);
            assert!(io.requests.is_empty());
        });
    }
}

#[cfg(test)]
mod history_retention_tests {
    use super::*;

    fn synced() -> ChatSession {
        let key = SessionKey {
            host_id: "host".into(),
            agent_id: "agent".into(),
            subagent_id: None,
        };
        let mut session = ChatSession::new(key, true);
        session.synced = true;
        session
    }

    #[test]
    fn interjection_wait_survives_a_duplicate_start_but_never_revives_a_stopped_run() {
        let mut session = synced();
        session.set_agent(json!({"status":"running","activeTurn":{"turnId":"parent"}}));
        session.live(
            &Value::Null,
            &json!({
                "type":"turn_waiting","turnId":"parent","waitingFor":"background_work"
            }),
        );
        session.live(
            &Value::Null,
            &json!({"type":"turn_started","turnId":"parent"}),
        );
        session.live(
            &Value::Null,
            &json!({"type":"turn_canceled","turnId":"previous"}),
        );
        assert_eq!(session.agent["activeTurn"]["waitingFor"], "background_work");
        assert!(session.running(false));
        session.live(
            &Value::Null,
            &json!({"type":"turn_canceled","turnId":"parent"}),
        );
        session.live(
            &Value::Null,
            &json!({"type":"turn_failed","turnId":"previous"}),
        );
        assert_eq!(session.agent["status"], "idle");
        assert_eq!(
            psess_protocol::helpers::stop_turn_id(&session.agent),
            Some("parent")
        );
        session.set_agent(json!({
            "status":"running","activeTurn":{"turnId":"parent"},"snapshotAvailability":"last_persisted"
        }));
        assert!(!session.running(true));
        assert!(session.agent["activeTurn"].is_null());
    }

    fn live(session: &mut ChatSession, seq: i64, item: Value) {
        session.apply_event_inner(&json!({"type": "agent_stream", "payload": {
            "agentId": "agent", "seq": seq, "epoch": "epoch",
            "timestamp": "2026-11-29T00:00:00Z",
            "event": {"type": "timeline", "provider": "omp", "turnId": "turn", "item": item},
        }}));
    }

    fn call(id: i64, status: &str) -> Value {
        json!({"type": "tool_call", "callId": format!("call-{id}"), "name": "bash", "status": status})
    }

    fn starts(session: &ChatSession) -> Vec<i64> {
        session
            .timeline
            .iter()
            .map(|entry| int_of(get(entry, "seqStart")))
            .collect()
    }

    #[test]
    fn long_stream_reuses_released_snapshots_without_changing_older_readers() {
        let mut session = synced();
        let chunk = "한글! ".repeat(128);
        let send = |session: &mut ChatSession, seq| {
            live(
                session,
                seq,
                json!({"type":"assistant_message","messageId":"reply","text":chunk}),
            );
            session.project();
        };
        send(&mut session, 1);
        send(&mut session, 2);
        let pinned = session.timeline.clone();
        send(&mut session, 3);
        let parser = session.timeline[0].clone();
        let mut rows = HashSet::new();
        let mut vectors = HashSet::new();
        for seq in 4..=256 {
            let displayed = session.timeline.clone();
            send(&mut session, seq);
            assert_eq!(displayed[0]["seqEnd"], seq - 1);
            assert_eq!(session.timeline[0]["seqEnd"], seq);
            if seq >= 8 {
                rows.insert(Rc::as_ptr(&session.timeline[0]));
                vectors.insert(session.timeline.as_ptr());
            }
        }
        assert_eq!(session.timeline[0]["item"]["text"], chunk.repeat(256));
        assert_eq!(
            session.timeline[0]["sourceSeqRanges"],
            json!([{"startSeq":1,"endSeq":256}])
        );
        assert_eq!(pinned[0]["item"]["text"], chunk.repeat(2));
        assert_eq!(pinned[0]["sourceSeqRanges"][0]["endSeq"], 2);
        assert_eq!(parser["item"]["text"], chunk.repeat(3));
        assert_eq!(parser["seqEnd"], 3);
        assert_eq!(rows.len(), 2, "only current and displayed rows rotate");
        assert_eq!(vectors.len(), 2, "the panel releases its previous vector");
    }

    #[test]
    fn recycled_stream_keeps_sparse_ranges_timestamps_and_interleaved_updates() {
        let mut session = synced();
        let mut displayed = session.timeline.clone();
        for seq in 1..=12 {
            let item = if seq % 3 == 0 {
                json!({"type":"tool_call","callId":"side","status":"running",
                    "detail":{"type":"bash","output":seq},"metadata":{"outOfBand":true}})
            } else if seq == 11 {
                json!({"type":"reasoning","text":"","ompRequest":{"totalTokens":25}})
            } else {
                json!({"type":"reasoning","text":format!("{seq},")})
            };
            let timestamp = (seq % 2 == 1 && seq != 11).then_some(seq);
            session.live_row(
                &json!({"epoch":"epoch","seq":seq,"timestamp":timestamp}),
                &json!({"item":item}),
            );
            session.project();
            if seq > 1 {
                let last_text = if seq % 3 == 1 { seq - 2 } else { seq - 1 };
                assert_eq!(displayed[0]["seqEnd"], last_text);
            }
            displayed = session.timeline.clone();
        }
        let reply = &session.timeline[0];
        assert_eq!(reply["item"]["text"], "1,2,4,5,7,8,10,");
        assert_eq!(reply["item"]["ompRequest"]["totalTokens"], 25);
        assert_eq!(reply["timestamp"], 7);
        assert_eq!(
            reply["sourceSeqRanges"],
            json!([
                {"startSeq":1,"endSeq":2},{"startSeq":4,"endSeq":5},
                {"startSeq":7,"endSeq":8},{"startSeq":10,"endSeq":11}
            ])
        );
        assert_eq!(session.timeline[1]["item"]["detail"]["output"], 12);
        assert_eq!(session.timeline[1]["sourceSeqRanges"][3]["endSeq"], 12);
    }

    #[test]
    fn adjacent_pages_join_across_side_activity_and_preserve_live_indexes() {
        let mut session = synced();
        let note = json!({"type":"notification","metadata":{"outOfBand":true}});
        let mut page = json!({"epoch":"epoch","entries":[
            {"seq":5,"item":note},
            {"seq":6,"sourceSeqRanges":[{"startSeq":6,"endSeq":6}],
                "item":{"type":"assistant_message","messageId":"text","text":"body"}},
            {"seq":7,"turnId":"turn","item":call(7,"running")},
            {"seq":8,"item":{"type":"todo","items":[{"text":"new"}]}},
            {"seq":9,"item":{"type":"compaction","status":"loading"}}
        ]});
        session.apply_page("tail", &mut page, false);
        session.project();
        let original = session.timeline.clone();
        for mut older in [
            json!({"epoch":"epoch","entries":[
                {"seq":3,"sourceSeqRanges":[{"startSeq":3,"endSeq":3}],
                    "item":{"type":"assistant_message","messageId":"text","text":"old "}},
                {"seq":4,"item":note}
            ]}),
            json!({"epoch":"epoch","entries":[
                {"seq":1,"item":{"type":"todo","items":[{"text":"old"}]}},
                {"seq":2,"turnId":"turn","item":call(2,"running")}
            ]}),
        ] {
            session.apply_page("before", &mut older, false);
        }
        session.project();
        assert_eq!(starts(&session), [1, 2, 3, 4, 5, 7, 8, 9]);
        assert_eq!(session.timeline[2]["item"]["text"], "old body");
        assert_eq!(
            session.timeline[2]["sourceSeqRanges"],
            json!([{"startSeq":3,"endSeq":3},{"startSeq":6,"endSeq":6}])
        );
        assert_eq!(original[1]["item"]["text"], "body");
        assert!(Rc::ptr_eq(&original[0], &session.timeline[4]));
        assert!(Rc::ptr_eq(&original[2], &session.timeline[5]));
        assert_eq!(session.latest_tasks()[0]["text"], "new");
        live(&mut session, 10, call(7, "completed"));
        live(&mut session, 11, call(2, "failed"));
        live(
            &mut session,
            12,
            json!({"type":"compaction","status":"skipped"}),
        );
        session.project();
        assert_eq!(session.timeline[1]["item"]["status"], "failed");
        assert_eq!(session.timeline[5]["item"]["status"], "completed");
        assert_eq!(session.timeline[7]["item"]["status"], "skipped");
        assert_eq!(original[2]["item"]["status"], "running");
    }

    #[test]
    fn cross_page_calls_and_discarded_whitespace_replay_in_source_order() {
        let mut session = synced();
        let mut tail = json!({"epoch":"epoch","entries":[
            {"seq":4,"item":{"type":"reasoning","text":" "}},
            {"seq":5,"item":{"type":"reasoning","text":"second"}},
            {"seq":6,"turnId":"turn","item":call(1,"failed")},
            {"seq":7,"item":{"type":"compaction","status":"completed"}}
        ]});
        session.apply_page("tail", &mut tail, false);
        session.project();
        let original = session.timeline.clone();
        let mut older = json!({"epoch":"epoch","entries":[
            {"seq":1,"turnId":"turn","item":{"type":"tool_call","callId":"call-1",
                "status":"running","detail":{"type":"bash","command":"build"}}},
            {"seq":2,"item":{"type":"compaction","status":"loading"}},
            {"seq":3,"item":{"type":"reasoning","text":"first"}}
        ]});
        session.apply_page("before", &mut older, false);
        session.project();
        assert_eq!(starts(&session), [1, 2, 3]);
        assert_eq!(session.timeline[0]["item"]["detail"]["command"], "build");
        assert_eq!(session.timeline[0]["item"]["status"], "failed");
        assert_eq!(session.timeline[1]["seqEnd"], 7);
        assert_eq!(session.timeline[2]["item"]["text"], "first second");
        assert_eq!(original[0]["item"]["text"], "second");
    }

    #[test]
    fn adjacent_cursor_with_overlapping_sources_reconciles_instead_of_joining_twice() {
        let mut session = synced();
        let mut tail = json!({"epoch":"epoch","entries":[
            {"seq":3,"item":{"type":"notification","metadata":{"outOfBand":true}}},
            {"seq":4,"item":{"type":"reasoning","text":"suffix"}}
        ]});
        session.apply_page("tail", &mut tail, false);
        session.project();
        let displayed = session.timeline.clone();
        let mut older = json!({"epoch":"epoch","endCursor":{"seq":2},"entries":[
            {"seq":1,"item":{"type":"user_message","text":"prompt"}},
            {"seqStart":2,"seqEnd":4,"sourceSeqRanges":[
                {"startSeq":2,"endSeq":2},{"startSeq":4,"endSeq":4}
            ],"item":{"type":"reasoning","text":"prefix suffix"}}
        ]});
        session.apply_page("before", &mut older, false);
        session.project();
        assert_eq!(starts(&session), [1, 2, 3]);
        assert_eq!(session.timeline[1]["item"]["text"], "prefix suffix");
        assert!(Rc::ptr_eq(&session.timeline[2], &displayed[0]));
        assert_eq!(displayed[1]["item"]["text"], "suffix");
    }

    #[test]
    fn overlapping_history_replaces_only_covered_text_and_sparse_tool_ranges() {
        let mut session = synced();
        let mut page = json!({"epoch":"epoch","hasOlder":true,"entries":[
            {"seq":3,"item":{"type":"assistant_message","messageId":"text","text":"middle"}},
            {"seq":4,"item":call(4, "running")},
            {"seq":5,"item":call(5, "completed")},
            {"seq":6,"item":call(4, "completed")}
        ]});
        session.apply_page("tail", &mut page, false);
        session.project();
        let original = session.timeline.clone();
        let mut older = json!({"epoch":"epoch","entries":[
            {"seq":1,"item":{"type":"user_message","text":"prompt"}},
            {"seq":2,"item":{"type":"assistant_message","messageId":"text","text":"prefix "}}
        ]});
        session.apply_page("before", &mut older, false);
        session.project();
        assert_eq!(session.timeline[1]["item"]["text"], "prefix middle");
        assert_eq!(original[0]["item"]["text"], "middle");
        let before_replay = session.timeline.clone();
        let mut replay = json!({"epoch":"epoch","entries":[
            {"seqStart":4,"seqEnd":7,"sourceSeqRanges":[
                {"startSeq":6,"endSeq":6},{"startSeq":4,"endSeq":4},
                {"startSeq":7,"endSeq":7}
            ],"item":call(4, "failed")}
        ]});
        session.apply_page("after", &mut replay, false);
        session.project();
        assert_eq!(starts(&session), [1, 2, 4, 5]);
        assert_eq!(session.timeline[1]["item"]["text"], "prefix middle");
        assert_eq!(session.timeline[2]["item"]["status"], "failed");
        assert_eq!(session.timeline[3]["item"]["callId"], "call-5");
        assert!(Rc::ptr_eq(&session.timeline[1], &before_replay[1]));
        assert!(Rc::ptr_eq(&session.timeline[3], &before_replay[3]));
        assert_eq!(original[1]["item"]["status"], "completed");
    }

    #[test]
    fn task_snapshot_outlives_bounded_replacement_but_not_clear_or_rewind() {
        let mut session = synced();
        let mut tail = json!({"epoch":"epoch","hasOlder":true,"entries":[
            {"seq":8,"item":call(8, "completed")}
        ],"latestTodo":{"seqEnd":3,"item":{"type":"todo","items":[{"text":"retained","completed":false}]}}});
        session.apply_page("tail", &mut tail, false);
        session.project();
        assert_eq!(starts(&session), [8]);
        assert_eq!(session.latest_tasks()[0]["text"], "retained");
        let mut newer = json!({"epoch":"epoch","hasOlder":true,"entries":[
            {"seq":12,"item":call(12, "completed")}
        ]});
        session.apply_page("tail", &mut newer, true);
        session.project();
        assert_eq!(session.latest_tasks()[0]["text"], "retained");
        live(&mut session, 13, json!({"type":"todo","items":[]}));
        session.project();
        assert!(session.latest_tasks().is_empty());
        live(
            &mut session,
            14,
            json!({"type":"todo","items":[{"text":"new"}]}),
        );
        session.project();
        assert_eq!(session.latest_tasks()[0]["text"], "new");
        let mut rewound = json!({"epoch":"rewind","hasOlder":true,"entries":[
            {"seq":20,"item":call(20, "completed")}
        ]});
        session.apply_page("tail", &mut rewound, false);
        session.project();
        assert!(session.latest_tasks().is_empty());
    }

    #[test]
    fn long_live_history_keeps_its_newest_entries_and_pages_the_rest() {
        let mut session = synced();
        live(
            &mut session,
            1,
            json!({"type": "todo", "items": [{"text": "ship", "completed": false}]}),
        );
        for seq in 2..TRIM_ENTRIES as i64 {
            live(&mut session, seq, call(seq, "completed"));
        }
        session.project();
        assert_eq!(
            session.timeline.len(),
            TRIM_ENTRIES - 1,
            "below the cut length"
        );
        assert!(!session.has_older);

        live(
            &mut session,
            TRIM_ENTRIES as i64,
            call(TRIM_ENTRIES as i64, "completed"),
        );
        session.project();
        let first = (TRIM_ENTRIES - RETAINED_ENTRIES) as i64 + 1;
        assert_eq!(
            starts(&session),
            (first..=TRIM_ENTRIES as i64).collect::<Vec<_>>()
        );
        // Exactly what a fresh open holds: the newest rows, the rest one page away.
        assert!(session.has_older);
        assert_eq!(session.start_cursor.as_ref().map(|c| c.seq), Some(first));
        assert_eq!(
            session.end_cursor.as_ref().map(|c| c.seq),
            Some(TRIM_ENTRIES as i64)
        );
        assert_eq!(session.rows.len(), RETAINED_ENTRIES);
        // The task list outlives its row.
        assert_eq!(session.latest_tasks()[0]["text"], "ship");

        // The stream goes on in place: a chunk still extends the latest message.
        let next = TRIM_ENTRIES as i64 + 1;
        live(
            &mut session,
            next,
            json!({"type": "assistant_message", "messageId": "m", "text": "Hel"}),
        );
        live(
            &mut session,
            next + 1,
            json!({"type": "assistant_message", "messageId": "m", "text": "lo"}),
        );
        // A kept call's later update lands on its own entry.
        live(&mut session, next + 2, call(TRIM_ENTRIES as i64, "failed"));
        session.project();
        assert_eq!(session.timeline.len(), RETAINED_ENTRIES + 1);
        let last = session.timeline.last().unwrap();
        assert_eq!(last["item"]["text"], "Hello");
        let updated = &session.timeline[RETAINED_ENTRIES - 1];
        assert_eq!(updated["item"]["callId"], format!("call-{TRIM_ENTRIES}"));
        assert_eq!(updated["item"]["status"], "failed");
    }

    #[test]
    fn history_a_view_reads_is_kept_whole_until_it_lets_go() {
        let mut session = synced();
        session.hold_history(true);
        for seq in 1..=(TRIM_ENTRIES as i64 + 50) {
            live(&mut session, seq, call(seq, "completed"));
        }
        session.project();
        assert_eq!(session.timeline.len(), TRIM_ENTRIES + 50);
        assert!(!session.has_older);

        let displayed = session.timeline.clone();
        session.hold_history(false);
        assert_eq!(session.timeline.len(), RETAINED_ENTRIES);
        assert!(session.has_older);
        assert_eq!(displayed[0]["seqStart"], 1);
        assert_eq!(
            session.timeline[0]["seqStart"],
            session.start_cursor.as_ref().unwrap().seq
        );
        live(&mut session, TRIM_ENTRIES as i64 + 51, call(0, "completed"));
        session.project();
        assert_eq!(session.timeline.len(), RETAINED_ENTRIES + 1);
    }

    #[test]
    fn returning_to_latest_keeps_only_reachable_turn_starts_and_the_open_turn() {
        let mut session = synced();
        session.hold_history(true);
        for seq in 1..=TRIM_ENTRIES + 50 {
            let turn = format!("t{seq}");
            session.live(
                &json!({"timestamp":seq}),
                &json!({"type":"turn_started","turnId":turn}),
            );
            session.live(
                &json!({"epoch":"epoch","seq":seq}),
                &json!({"type":"timeline","turnId":turn,"item":call(seq as i64, "completed")}),
            );
        }
        session.live(
            &json!({"timestamp":999}),
            &json!({"type":"turn_started","turnId":"open"}),
        );
        session.project();
        let previous = session.turns.clone();
        session.hold_history(false);
        assert_eq!(previous["t1"]["startedAt"], 1);
        assert!(!session.turns.contains_key("t1"));
        assert_eq!(session.turns.len(), RETAINED_ENTRIES + 1);
        let first = &session.timeline[0];
        assert_eq!(
            session.turns[str_of(&first["turnId"])]["startedAt"],
            first["seqStart"]
        );
        assert_eq!(session.turns["open"]["startedAt"], 999);
    }

    #[test]
    fn catch_up_settling_without_a_final_row_releases_deferred_trim() {
        let mut session = synced();
        session.queue.push_back(LoadOp::Tail {
            force_replace: false,
        });
        for seq in 1..=TRIM_ENTRIES as i64 {
            live(&mut session, seq, call(seq, "completed"));
        }
        session.project();
        assert_eq!(session.timeline[0]["seqStart"], 1);
        session.queue.pop_front();
        session.project();
        assert_eq!(session.timeline.len(), RETAINED_ENTRIES);
        assert_eq!(session.end_cursor.unwrap().seq, TRIM_ENTRIES as i64);
    }

    #[test]
    fn a_cut_never_splits_an_entry_or_drops_a_call_the_turn_still_runs() {
        // An early call finishes late: its entry reaches into the kept rows.
        let mut session = synced();
        for seq in 1..=TRIM_ENTRIES as i64 {
            live(
                &mut session,
                seq,
                call(seq, if seq == 150 { "running" } else { "completed" }),
            );
        }
        live(
            &mut session,
            TRIM_ENTRIES as i64 + 1,
            call(150, "completed"),
        );
        session.project();
        assert_eq!(
            starts(&session)[0],
            150,
            "cut before the entry that spans it"
        );
        assert_eq!(session.timeline[0]["item"]["status"], "completed");
        assert_eq!(session.start_cursor.as_ref().map(|c| c.seq), Some(150));

        // A call the open turn has not finished stays, however old.
        let mut session = synced();
        session.agent = Arc::new(json!({"status": "running", "activeTurn": {"turnId": "turn"}}));
        for seq in 1..=TRIM_ENTRIES as i64 {
            live(
                &mut session,
                seq,
                call(seq, if seq == 40 { "running" } else { "completed" }),
            );
        }
        session.project();
        assert_eq!(starts(&session)[0], 40);
        live(&mut session, TRIM_ENTRIES as i64 + 1, call(40, "completed"));
        session.project();
        assert_eq!(session.timeline[0]["item"]["status"], "completed");
        assert_eq!(session.timeline.len(), TRIM_ENTRIES - 39);
    }
}
