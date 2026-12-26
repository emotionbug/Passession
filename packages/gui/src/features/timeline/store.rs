//! Module-level replicas survive hidden tabs without retaining daemon viewers.
//! Each mounted view contributes visibility; the last hidden view starts the
//! session's subscription grace period. The app routes core batches, worker
//! wakes and owned timer events here before widget dispatch.

use super::composer_bridge;
use super::json::*;
use super::session::{ActionKind, ChatSession, Io, Pending, RequestRoute, SessionKey};
use crate::common::{CoreRecipients, UiContext, UiEffect};
use makepad_widgets::{Cx, Event};
use psess_gui_core::{CoreEvent, CoreHandle, RequestId, response_error};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
struct HostRecord {
    connected: Option<bool>,
    server_info: Value,
}

/// Lookups during painting borrow all three keys: host, parent, child.
type HiddenSubagents = HashMap<String, HashMap<String, HashSet<String>>>;

struct SessionView {
    key: SessionKey,
    owner: Option<makepad_widgets::TimerOwner>,
    window_id: String,
    visible: bool,
    /// The view shows rows older than the newest ones, or has something open
    /// that refers to one: the session keeps all of its history meanwhile.
    holds_history: bool,
}

pub struct TimelineStore {
    pub sessions: HashMap<SessionKey, ChatSession>,
    timer_sessions: HashMap<u64, SessionKey>,
    dirty_projections: HashSet<SessionKey>,
    hosts: HashMap<String, HostRecord>,
    requests: HashMap<RequestId, RequestRoute>,
    core: Option<CoreHandle>,
    app_visible: bool,
    views: HashMap<u64, SessionView>,
    readers: HashMap<SessionKey, Vec<u64>>,
    windows: HashMap<String, bool>,
    /// provider-store.ts `hiddenFromTrack`: finished provider subagents that
    /// "Delete finished subagents" could only hide, because their daemon lacks
    /// `providerSubagentDelete`. App-wide for this app session; a later
    /// `running` descriptor for the child (it ran again) brings it back.
    hidden_subagents: HiddenSubagents,
    pub(super) hidden_subagents_revision: u64,
}

thread_local! {
    static STORE: RefCell<TimelineStore> = RefCell::new(TimelineStore::new());
}

pub fn with_store<R>(f: impl FnOnce(&mut TimelineStore) -> R) -> R {
    STORE.with(|store| f(&mut store.borrow_mut()))
}

/// Connection events arrive before the debounced State snapshot. Use the
/// last observed transport state; State is only a fallback before an event.
fn host_facts(ui: &UiContext, record: Option<&HostRecord>, host_id: &str) -> (bool, Value) {
    let row = ui.host(host_id);
    let connected = record
        .and_then(|r| r.connected)
        .or_else(|| row.map(|row| get(row, "status") == "connected"))
        .unwrap_or(false);
    let server_info = ui
        .server_infos
        .get(host_id)
        .cloned()
        .or_else(|| {
            row.map(|row| get(row, "serverInfo").clone())
                .filter(|v| v.is_object())
        })
        .or_else(|| record.map(|r| r.server_info.clone()))
        .unwrap_or(Value::Null);
    (connected, server_info)
}

impl TimelineStore {
    fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            timer_sessions: HashMap::new(),
            dirty_projections: HashSet::new(),
            hosts: HashMap::new(),
            requests: HashMap::new(),
            core: None,
            app_visible: true,
            views: HashMap::new(),
            readers: HashMap::new(),
            windows: HashMap::new(),
            hidden_subagents: HashMap::new(),
            hidden_subagents_revision: 0,
        }
    }

    fn server_info(&self, host_id: &str) -> Value {
        self.hosts
            .get(host_id)
            .map(|h| h.server_info.clone())
            .unwrap_or(Value::Null)
    }

    /// provider-store.ts `hideFromTrack`: a child whose current descriptor is
    /// running stays on the track.
    pub fn hide_subagents<'a>(
        &mut self,
        host_id: &str,
        parent_agent_id: &str,
        ids: impl IntoIterator<Item = &'a str>,
    ) {
        let parent = SessionKey {
            host_id: host_id.to_owned(),
            agent_id: parent_agent_id.to_owned(),
            subagent_id: None,
        };
        let running: HashSet<_> = self
            .sessions
            .get(&parent)
            .into_iter()
            .flat_map(|s| s.subagents.iter())
            .filter(|child| child["status"] == "running")
            .filter_map(|child| child["id"].as_str())
            .collect();
        let mut hidden = ids
            .into_iter()
            .filter(|id| !running.contains(id))
            .peekable();
        if hidden.peek().is_some() {
            let ids = self
                .hidden_subagents
                .entry(parent.host_id)
                .or_default()
                .entry(parent.agent_id)
                .or_default();
            let before = ids.len();
            ids.extend(hidden.map(str::to_owned));
            if ids.len() != before {
                self.hidden_subagents_revision += 1;
            }
        }
    }

    pub fn subagent_hidden(&self, host_id: &str, parent_agent_id: &str, id: &str) -> bool {
        self.hidden_subagents
            .get(host_id)
            .and_then(|parents| parents.get(parent_agent_id))
            .is_some_and(|ids| ids.contains(id))
    }

    /// provider-store.ts `applyUpdate`: an upsert reporting `running` returns
    /// a dismissed child to the track.
    fn note_subagent_update(&mut self, host_id: &str, event: &Value) {
        let payload = get(event, "payload");
        if get(payload, "kind") != "upsert" {
            return;
        }
        let child = get(payload, "subagent");
        self.unhide_if_running(host_id, str_of(get(child, "parentAgentId")), child);
    }

    /// provider-store.ts `replaceList`: the same rule for a listed child.
    fn note_subagent_list(&mut self, host_id: &str, parent_agent_id: &str, children: &[Value]) {
        if self
            .hidden_subagents
            .get(host_id)
            .is_some_and(|parents| parents.contains_key(parent_agent_id))
        {
            for child in children {
                self.unhide_if_running(host_id, parent_agent_id, child);
            }
        }
    }

    fn unhide_if_running(&mut self, host_id: &str, parent_agent_id: &str, child: &Value) {
        if child["status"] == "running"
            && let Some(parents) = self.hidden_subagents.get_mut(host_id)
            && let Some(ids) = parents.get_mut(parent_agent_id)
            && ids.remove(str_of(&child["id"]))
        {
            self.hidden_subagents_revision += 1;
            if !ids.is_empty() {
                return;
            }
            parents.remove(parent_agent_id);
            if parents.is_empty() {
                self.hidden_subagents.remove(host_id);
            }
        }
    }

    /// Runs `f` with one session and its host plumbing.
    pub fn with_session<R>(
        &mut self,
        cx: &mut Cx,
        effects: &mut Vec<UiEffect>,
        key: &SessionKey,
        f: impl FnOnce(&mut ChatSession, &mut Io) -> R,
    ) -> Option<R> {
        let session = self.sessions.get_mut(key)?;
        let core = self.core.as_ref()?;
        let server_info = self
            .hosts
            .get(&key.host_id)
            .map(|h| &h.server_info)
            .unwrap_or(&Value::Null);
        let create_handoff = !key.is_subagent()
            && composer_bridge::create_handoff_active(&key.host_id, &key.agent_id);
        let projection_pending = session.projection_pending();
        let mut io = Io {
            cx,
            core,
            server_info,
            requests: &mut self.requests,
            timer_sessions: &mut self.timer_sessions,
            replies: Default::default(),
            effects,
            create_handoff,
        };
        let result = f(session, &mut io);
        match (projection_pending, session.projection_pending()) {
            (false, true) => {
                self.dirty_projections.insert(key.clone());
            }
            (true, false) => {
                self.dirty_projections.remove(key);
            }
            _ => {}
        }
        if session.ended_create_handoff {
            session.ended_create_handoff = false;
            if !key.is_subagent() {
                composer_bridge::clear_create_handoff(&key.host_id, &key.agent_id);
            }
        }
        Some(result)
    }

    fn flush_projections(&mut self) {
        for key in self.dirty_projections.drain() {
            if let Some(session) = self.sessions.get_mut(&key) {
                session.project();
            }
        }
    }

    fn on_timer(&mut self, cx: &mut Cx, effects: &mut Vec<UiEffect>, event: &Event, timer_id: u64) {
        if let Some(key) = self.timer_sessions.remove(&timer_id) {
            self.with_session(cx, effects, &key, |session, io| session.on_timer(io, event));
            self.flush_projections();
            // Wake presenters after a store-owned tick without delivering the raw
            // timer to them. The retry may publish a new snapshot/loading status.
            self.notify_views(&key);
        }
    }

    fn readers(&self, key: &SessionKey) -> impl Iterator<Item = &SessionView> {
        self.readers
            .get(key)
            .into_iter()
            .flatten()
            .map(move |id| &self.views[id])
    }

    fn notify_views(&self, key: &SessionKey) {
        for view in self.readers(key) {
            crate::common::wake::notify(view.owner);
        }
    }

    fn route_readers(&self, key: &SessionKey, recipients: &mut CoreRecipients) {
        for view in self.readers(key) {
            recipients.add_reader(view.owner);
        }
    }

    pub(crate) fn route_response(
        &self,
        id: &str,
        result: &Result<Value, psess_gui_core::CoreError>,
        recipients: &mut CoreRecipients,
    ) -> bool {
        let Some(route) = self.requests.get(id) else {
            return false;
        };
        match &route.pending {
            // A fresh descriptor list can also reveal a formerly hidden child
            // in other tracks. That change is not private to the requesting pane.
            Pending::Subagents => return false,
            Pending::Action { replies, .. } if replies.strong_count() == 0 => return true,
            // Read results are private to the requesting panel.
            // A host notice, even on a read, is published in the shared snapshot.
            Pending::Action {
                kind:
                    ActionKind::Search { .. }
                    | ActionKind::ToolDetail { .. }
                    | ActionKind::OutlineMenu
                    | ActionKind::ListPrompts { .. }
                    | ActionKind::LookupFile { .. }
                    | ActionKind::ProbeFolder { .. },
                owner: Some(owner),
                ..
            } if !result
                .as_ref()
                .is_ok_and(|body| body.get("notice").is_some()) =>
            {
                recipients.add_reader(Some(*owner));
            }
            _ => self.route_readers(&route.key, recipients),
        }
        true
    }

    fn forget_reader(&mut self, id: u64, key: &SessionKey) {
        if let Some(ids) = self.readers.get_mut(key) {
            ids.retain(|reader| *reader != id);
            if ids.is_empty() {
                self.readers.remove(key);
            }
        }
    }

    /// A panel shows this conversation: create its replica on first sight.
    pub fn ensure(
        &mut self,
        cx: &mut Cx,
        ui: &mut UiContext,
        key: &SessionKey,
        view: u64,
        visible: bool,
    ) {
        if self.core.is_none() {
            self.core = Some(ui.core.clone());
        }
        let (connected, server_info) = host_facts(ui, self.hosts.get(&key.host_id), &key.host_id);
        let record = self.hosts.entry(key.host_id.clone()).or_default();
        if !server_info.is_null() {
            record.server_info = server_info;
        }
        self.sessions
            .entry(key.clone())
            .or_insert_with(|| ChatSession::new(key.clone(), connected));
        let holds_history = self
            .views
            .get(&view)
            .is_some_and(|previous| previous.key == *key && previous.holds_history);
        if let Some(previous) = self.views.remove(&view) {
            self.forget_reader(view, &previous.key);
            if previous.key != *key && previous.key.is_subagent() {
                self.release_unviewed(cx, &previous.key);
            }
        }
        self.readers.entry(key.clone()).or_default().push(view);
        self.views.insert(
            view,
            SessionView {
                key: key.clone(),
                owner: cx.timer_owner(),
                window_id: ui.window_id.clone(),
                visible,
                holds_history,
            },
        );
        let mut effects = std::mem::take(&mut ui.effects);
        self.refresh_visibility(cx, &mut effects, key);
        ui.effects = effects;
    }

    fn refresh_visibility(&mut self, cx: &mut Cx, effects: &mut Vec<UiEffect>, key: &SessionKey) {
        let visible = self.app_visible
            && self.readers(key).any(|view| {
                view.visible && self.windows.get(&view.window_id).copied().unwrap_or(true)
            });
        self.with_session(cx, effects, key, |session, io| {
            session.set_visible(io, visible)
        });
    }

    pub fn set_view_visible(&mut self, cx: &mut Cx, view: u64, visible: bool) {
        let Some(view) = self.views.get_mut(&view) else {
            return;
        };
        if view.visible == visible {
            return;
        }
        view.visible = visible;
        let key = view.key.clone();
        self.refresh_visibility(cx, &mut Vec::new(), &key);
    }

    /// A view started or stopped showing history older than the newest rows.
    pub fn set_view_holds_history(&mut self, view: u64, holds: bool) {
        let Some(view) = self.views.get_mut(&view) else {
            return;
        };
        if view.holds_history == holds {
            return;
        }
        view.holds_history = holds;
        let key = view.key.clone();
        self.refresh_history_hold(&key);
    }

    fn refresh_history_hold(&mut self, key: &SessionKey) {
        let held = self.readers(key).any(|view| view.holds_history);
        if let Some(session) = self.sessions.get_mut(key) {
            let version = session.version;
            session.hold_history(held);
            if session.version != version {
                // The last reader can release its hold after layout, outside
                // core dispatch. Other panes must also retire the old snapshot.
                self.notify_views(key);
            }
        }
    }

    pub(super) fn view_matches(&self, view: u64, key: &SessionKey) -> bool {
        self.views.get(&view).is_some_and(|v| &v.key == key)
    }

    pub fn release_view(&mut self, cx: &mut Cx, view_id: u64) {
        let Some(view) = self.views.remove(&view_id) else {
            return;
        };
        self.forget_reader(view_id, &view.key);
        self.release_unviewed(cx, &view.key);
    }

    fn release_unviewed(&mut self, cx: &mut Cx, key: &SessionKey) {
        if self.readers.contains_key(key) {
            self.refresh_visibility(cx, &mut Vec::new(), key);
            self.refresh_history_hold(key);
        } else {
            self.release(cx, key);
        }
    }

    fn release_window(&mut self, cx: &mut Cx, window: &str) {
        self.windows.remove(window);
        let ids: Vec<_> = self
            .views
            .iter()
            .filter_map(|(&id, view)| (view.window_id == window).then_some(id))
            .collect();
        for id in ids {
            self.release_view(cx, id);
        }
    }

    pub(super) fn cancel_read(&mut self, id: &RequestId) {
        if self.requests.remove(id).is_some()
            && let Some(core) = &self.core
        {
            core.cancel_request(id);
        }
    }

    fn set_window_visible(&mut self, cx: &mut Cx, window: &str, visible: bool) {
        if self.windows.get(window).copied() == Some(visible) {
            return;
        }
        self.windows.insert(window.to_owned(), visible);
        let keys: HashSet<_> = self
            .views
            .values()
            .filter(|view| view.window_id == window)
            .map(|view| view.key.clone())
            .collect();
        for key in keys {
            self.refresh_visibility(cx, &mut Vec::new(), &key);
        }
    }

    /// The tab closed: the chat leaves the selective-delivery set and its
    /// create handoff ends (viewed-timeline-sync.ts commitDesiredMembership).
    pub fn release(&mut self, cx: &mut Cx, key: &SessionKey) {
        let mut effects = Vec::new();
        self.with_session(cx, &mut effects, key, |session, io| session.dispose(io));
        if self.sessions.remove(key).is_some() {
            self.dirty_projections.remove(key);
            self.requests.retain(|_, route| route.key != *key);
            if !key.is_subagent() {
                composer_bridge::clear_create_handoff(&key.host_id, &key.agent_id);
            }
        }
    }

    fn keys_for_host(&self, host_id: &str) -> Vec<SessionKey> {
        self.sessions
            .keys()
            .filter(|k| k.host_id == host_id)
            .cloned()
            .collect()
    }

    // Responses have a single request owner. Move its page into the replica
    // instead of copying every message, attachment and tool result. Dispatch
    // in wire order: a host remap can change the owner of the next response.
    fn dispatch_batch(
        &mut self,
        cx: &mut Cx,
        effects: &mut Vec<UiEffect>,
        events: &mut Vec<CoreEvent>,
    ) {
        events.retain_mut(|event| {
            let CoreEvent::Response {
                request_id, result, ..
            } = event
            else {
                self.on_core_event(cx, effects, event);
                return true;
            };
            let Some(route) = self.requests.remove(request_id) else {
                return true;
            };
            if matches!(&route.pending, Pending::Action { replies, .. } if replies.strong_count() == 0)
            {
                return false;
            }
            let result =
                std::mem::replace(result, Ok(Value::Null)).and_then(
                    |payload| match response_error(&payload, &route.request_type) {
                        Some(error) => Err(error),
                        None => Ok(payload),
                    },
                );
            let key = route.key;
            let listed = self.with_session(cx, effects, &key, |s, io| {
                match route.pending {
                    Pending::Membership { generation } => {
                        s.on_membership_response(io, request_id, generation, result)
                    }
                    Pending::Fetch {
                        direction,
                        force_replace,
                        generation,
                    } => s.on_fetch(io, request_id, direction, force_replace, generation, result),
                    Pending::Subagents => return s.on_subagents(request_id, result),
                    Pending::Action { kind, replies, .. } => {
                        if let Some(replies) = replies.upgrade() {
                            s.on_action(kind, result, &replies);
                        }
                    }
                }
                None
            });
            if let Some(Some(children)) = listed {
                self.note_subagent_list(&key.host_id, &key.agent_id, &children);
            }
            false
        });
    }

    fn dispatch_to_readers(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        self.dispatch_batch(cx, &mut ui.effects, &mut ui.events);
        // Suspended, buffered or foreign-observation rows did not publish.
        for key in &self.dirty_projections {
            self.route_readers(key, &mut ui.core_recipients);
        }
        self.flush_projections();
    }

    fn on_core_event(&mut self, cx: &mut Cx, effects: &mut Vec<UiEffect>, event: &CoreEvent) {
        match event {
            CoreEvent::Connected {
                host_id,
                server_info,
            } => {
                let record = self.hosts.entry(host_id.clone()).or_default();
                record.connected = Some(true);
                record.server_info = server_info.clone();
                for key in self.keys_for_host(host_id) {
                    self.with_session(cx, effects, &key, |s, io| s.connection_changed(io, true));
                }
            }
            CoreEvent::Disconnected { host_id, .. } => {
                self.hosts.entry(host_id.clone()).or_default().connected = Some(false);
                for key in self.keys_for_host(host_id) {
                    self.with_session(cx, effects, &key, |s, io| s.connection_changed(io, false));
                }
            }
            CoreEvent::HostResync { host_id } => {
                for key in self.keys_for_host(host_id) {
                    self.with_session(cx, effects, &key, |s, io| s.recover_delivery_gap(io));
                }
            }
            CoreEvent::HostEvent { host_id, event } => {
                let ty = str_of(get(event, "type"));
                if ty == "host.identity_changed" || ty == "host.merged" {
                    self.remap_host(cx, event);
                    return;
                }
                if ty == "agent.provider_subagents.update" {
                    self.note_subagent_update(host_id, event);
                }
                if self.sessions.is_empty() {
                    return;
                }
                // Each timeline stream belongs to exactly one conversation. The
                // session still checks visibility and observation ownership.
                let payload = &event["payload"];
                let target = match ty {
                    "agent_stream" | "agent.timeline.replacement" => {
                        Some((&payload["agentId"], None))
                    }
                    "agent.provider_subagents.update" if payload["kind"] == "timeline" => {
                        let Some(child) = payload["subagentId"].as_str() else {
                            return;
                        };
                        Some((&payload["parentAgentId"], Some(child)))
                    }
                    _ => None,
                };
                if let Some((agent, child)) = target {
                    if let Some(agent) = agent.as_str() {
                        let key = SessionKey {
                            host_id: host_id.clone(),
                            agent_id: agent.to_owned(),
                            subagent_id: child.map(str::to_owned),
                        };
                        self.with_session(cx, effects, &key, |s, io| s.on_event(io, event));
                    }
                    return;
                }
                let subscription = ty.starts_with("subscription.");
                let recipients = [
                    payload["agentId"].as_str(),
                    payload["agent"]["id"].as_str(),
                    payload["parentAgentId"].as_str(),
                    payload["subagent"]["parentAgentId"].as_str(),
                ];
                if !subscription && recipients.iter().all(Option::is_none) {
                    return;
                }
                let keys: Vec<_> = self
                    .sessions
                    .keys()
                    .filter(|key| {
                        key.host_id == *host_id
                            && (subscription || recipients.contains(&Some(key.agent_id.as_str())))
                    })
                    .cloned()
                    .collect();
                for key in keys {
                    self.with_session(cx, effects, &key, |s, io| {
                        if subscription {
                            s.on_subscription_event(io, event);
                        } else {
                            s.on_event(io, event);
                        }
                    });
                }
            }
            CoreEvent::Response { .. } | CoreEvent::State { .. } | CoreEvent::Error { .. } => {}
        }
    }

    /// The core re-keys a host whose server id became known (or merged).
    fn remap_host(&mut self, cx: &mut Cx, event: &Value) {
        let payload = get(event, "payload");
        let (Some(previous), Some(next)) = (
            non_empty_str(get(payload, "previousHostId")),
            non_empty_str(get(payload, "hostId")),
        ) else {
            return;
        };
        if previous == next {
            return;
        }
        if let Some(record) = self.hosts.remove(previous) {
            self.hosts.entry(next.to_owned()).or_insert(record);
        }
        for view in self.views.values_mut() {
            if view.key.host_id == previous {
                view.key.host_id = next.to_owned();
            }
        }
        if let Some(moved) = self.hidden_subagents.remove(previous) {
            self.hidden_subagents_revision += 1;
            let parents = self.hidden_subagents.entry(next.to_owned()).or_default();
            for (parent, ids) in moved {
                parents.entry(parent).or_default().extend(ids);
            }
        }
        let moved: Vec<SessionKey> = self.keys_for_host(previous);
        for key in moved {
            let mut next_key = key.clone();
            next_key.host_id = next.to_owned();
            if let Some(mut ids) = self.readers.remove(&key) {
                self.readers
                    .entry(next_key.clone())
                    .or_default()
                    .append(&mut ids);
            }
            if self.sessions.contains_key(&next_key) {
                // The canonical host already has its own observation. Retire
                // the duplicate, not the connected reader and its in-flight page.
                for route in self.requests.values_mut() {
                    if route.key == key && matches!(route.pending, Pending::Action { .. }) {
                        route.key = next_key.clone();
                    }
                }
                self.release(cx, &key);
                self.refresh_history_hold(&next_key);
                self.refresh_visibility(cx, &mut Vec::new(), &next_key);
                continue;
            }
            if let Some(mut session) = self.sessions.remove(&key) {
                session.key = next_key.clone();
                for timer in session.timers() {
                    if !timer.is_empty() {
                        self.timer_sessions.insert(timer.0, next_key.clone());
                    }
                }
                self.dirty_projections.remove(&next_key);
                if self.dirty_projections.remove(&key) {
                    self.dirty_projections.insert(next_key.clone());
                }
                for route in self.requests.values_mut() {
                    if route.key == key {
                        route.key = next_key.clone();
                    }
                }
                self.sessions.insert(next_key, session);
            }
        }
    }
}

/// Once per relevant application event, before widget dispatch.
pub fn handle_event(cx: &mut Cx, event: &Event, ui: &mut UiContext) {
    if let Event::Timer(timer) = event {
        with_store(|store| store.on_timer(cx, &mut ui.effects, event, timer.timer_id));
        return;
    }
    if ui.targeted_core() {
        with_store(|store| store.dispatch_to_readers(cx, ui));
        return;
    }
    super::mermaid::handle_event(cx, event);
    super::attachment_export::handle_event(event);
    if ui
        .events
        .iter()
        .any(|event| matches!(event, CoreEvent::State { .. }))
    {
        super::images::sync_hosts(cx, &ui.state);
    }
    if matches!(event, Event::Signal) {
        super::highlight::poll(cx);
    }
    with_store(|store| {
        if store.core.is_none() {
            store.core = Some(ui.core.clone());
        }
        store.dispatch_batch(cx, &mut ui.effects, &mut ui.events);
        super::images::handle_event(cx, event, &ui.events);
        match event {
            Event::Foreground | Event::Resume | Event::Background | Event::Pause => {
                let visible = matches!(event, Event::Foreground | Event::Resume);
                if store.app_visible != visible {
                    store.app_visible = visible;
                    // Only displayed views can change visibility with the app.
                    // Home and hidden browser pages also retire streaming offscreen tabs.
                    let mut keys: HashSet<_> = store
                        .views
                        .values()
                        .filter(|view| {
                            view.visible && store.windows.get(&view.window_id) != Some(&false)
                        })
                        .map(|view| view.key.clone())
                        .collect();
                    let home = !visible
                        && cfg!(any(
                            target_os = "android",
                            target_os = "ios",
                            target_arch = "wasm32"
                        ));
                    if home {
                        keys.extend(store.timer_sessions.values().cloned());
                    }
                    for key in keys {
                        store.with_session(cx, &mut ui.effects, &key, |s, io| {
                            if home {
                                s.enter_background(io);
                            } else {
                                s.set_visible(io, visible);
                                if visible {
                                    s.resume_foreground(io);
                                }
                            }
                        });
                    }
                }
            }
            _ => {}
        }
        store.flush_projections();
    });
}

/// Shell lifecycle, independent of keyboard focus: tray/dormant windows do not
/// contribute viewers. Native minimized visibility is not exposed by Makepad.
pub fn set_window_visible(cx: &mut Cx, window: &str, visible: bool) {
    with_store(|store| store.set_window_visible(cx, window, visible));
}

/// A destroyed secondary window drops its roots without closing each tab.
/// Tray-hidden and dormant windows keep their views for reuse.
pub(crate) fn release_window(cx: &mut Cx, window: &str) {
    with_store(|store| store.release_window(cx, window));
}

pub fn server_info(host_id: &str) -> Value {
    with_store(|store| store.server_info(host_id))
}

#[cfg(test)]
mod hidden_subagent_tests {
    use super::*;
    use serde_json::json;

    fn upsert(parent: &str, id: &str, status: &str) -> Value {
        json!({"type": "agent.provider_subagents.update", "payload": {"kind": "upsert",
            "subagent": {"id": id, "parentAgentId": parent, "status": status}}})
    }

    /// Without daemon deletion, hidden finished children belong to the app,
    /// not to one panel or session: later descriptor updates and list
    /// refreshes keep them hidden; only a child that runs again returns.
    #[test]
    fn hidden_provider_subagents_stay_hidden_until_they_run_again() {
        let mut store = TimelineStore::new();
        store.hide_subagents("host", "parent", ["a", "b"]);
        assert!(store.subagent_hidden("host", "parent", "a"));
        assert!(!store.subagent_hidden("host", "other", "a"));
        assert!(!store.subagent_hidden("other", "parent", "a"));

        store.note_subagent_update("host", &upsert("parent", "a", "completed"));
        store.note_subagent_update("host", &upsert("parent", "c", "running"));
        store.note_subagent_list(
            "host",
            "parent",
            &[
                json!({"id": "a", "status": "completed"}),
                json!({"id": "b", "status": "failed"}),
                json!({"id": "c", "status": "running"}),
            ],
        );
        assert!(store.subagent_hidden("host", "parent", "a"));
        assert!(store.subagent_hidden("host", "parent", "b"));

        store.note_subagent_update("host", &upsert("parent", "a", "running"));
        assert!(!store.subagent_hidden("host", "parent", "a"));
        store.note_subagent_list("host", "parent", &[json!({"id": "b", "status": "running"})]);
        assert!(!store.subagent_hidden("host", "parent", "b"));
    }

    #[test]
    fn hidden_provider_subagents_follow_a_rekeyed_host() {
        let mut store = TimelineStore::new();
        store.hide_subagents("address", "parent", ["a"]);
        store.hide_subagents("server", "parent", ["b"]);
        store.hide_subagents("address", "other", ["b"]);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        store.remap_host(&mut cx, &json!({"type": "host.identity_changed", "payload": {"previousHostId": "address", "hostId": "server"}}));
        assert!(store.subagent_hidden("server", "parent", "a"));
        assert!(!store.subagent_hidden("address", "parent", "a"));
        assert!(store.subagent_hidden("server", "parent", "b"));
        store.note_subagent_update("server", &upsert("parent", "b", "running"));
        assert!(!store.subagent_hidden("server", "parent", "b"));
        assert!(store.subagent_hidden("server", "other", "b"));
    }

    #[test]
    fn dispatch_flushes_only_dirty_sessions_once() {
        let mut store = TimelineStore::new();
        let dirty = SessionKey {
            host_id: "host".into(),
            agent_id: "dirty".into(),
            subagent_id: None,
        };
        let clean = SessionKey {
            agent_id: "clean".into(),
            ..dirty.clone()
        };
        for key in [&dirty, &clean] {
            store
                .sessions
                .insert(key.clone(), ChatSession::new(key.clone(), true));
        }
        let dirty_version = store.sessions[&dirty].version;
        let clean_version = store.sessions[&clean].version;
        store.dirty_projections.insert(dirty.clone());
        store.flush_projections();
        store.flush_projections();
        assert_eq!(store.sessions[&dirty].version, dirty_version + 1);
        assert_eq!(store.sessions[&clean].version, clean_version);
    }
}

#[cfg(test)]
mod queue_recovery_tests {
    use super::*;
    use psess_gui_core::{CoreConfig, GuiCore};
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn two_windows_keep_separate_results_and_closing_one_releases_only_its_views() {
        use makepad_widgets::TimerOwner;
        use std::rc::Rc;
        let dir = std::env::temp_dir().join(format!("psess-timeline-{}", uuid::Uuid::new_v4()));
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
        let mut store = TimelineStore::new();
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let parent = SessionKey {
            host_id: "server".into(),
            agent_id: "agent".into(),
            subagent_id: None,
        };
        let alias = SessionKey {
            host_id: "address".into(),
            ..parent.clone()
        };
        let child = SessionKey {
            subagent_id: Some("child".into()),
            ..parent.clone()
        };
        let main = TimerOwner {
            group: 12,
            target: 1,
        };
        let second = TimerOwner {
            group: 13,
            target: 2,
        };
        let sheet = TimerOwner {
            group: 13,
            target: 3,
        };
        ui.window_id = "main".into();
        cx.set_timer_owner(Some(main));
        store.ensure(&mut cx, &mut ui, &parent, 1, true);
        store.sessions.get_mut(&parent).unwrap().agent = Arc::new(json!({"title":"canonical"}));
        ui.window_id = "second".into();
        cx.set_timer_owner(Some(second));
        store.ensure(&mut cx, &mut ui, &alias, 2, true);
        cx.set_timer_owner(Some(sheet));
        store.ensure(&mut cx, &mut ui, &child, 3, true);
        store.ensure(&mut cx, &mut ui, &child, 4, true);
        let sibling = SessionKey {
            subagent_id: Some("sibling".into()),
            ..parent.clone()
        };
        store.ensure(&mut cx, &mut ui, &sibling, 3, true);
        assert!(store.sessions.contains_key(&child));
        store.ensure(&mut cx, &mut ui, &child, 3, true);
        assert!(!store.sessions.contains_key(&sibling));
        store.release_view(&mut cx, 3);
        assert!(store.sessions.contains_key(&child));
        let mut issue = |key: &SessionKey, owner| {
            cx.set_timer_owner(Some(owner));
            let inbox = Rc::new(RefCell::new(Vec::new()));
            let id = store
                .with_session(&mut cx, &mut ui.effects, key, |s, io| {
                    io.replies = Rc::downgrade(&inbox);
                    s.action(
                        io,
                        ActionKind::Search { token: 1 },
                        "agent.timeline.search.request",
                        "agent.timeline.search.response",
                        json!({"query":"query"}),
                    )
                })
                .unwrap();
            (id, inbox)
        };
        let (a, one) = issue(&parent, main);
        let (b, two) = issue(&alias, second);
        let (private, private_inbox) = issue(&alias, second);
        let response = |request_id, seq: i64| CoreEvent::Response {
            host_id: "server".into(),
            request_id,
            result: Ok(json!({"locations":[{"seq":seq}]})),
        };
        let mut events = vec![
            CoreEvent::HostEvent {
                host_id: "address".into(),
                event: json!({"type":"host.identity_changed","payload":{
                    "previousHostId":"address","hostId":"server"}}),
            },
            response(b, 2),
            response("another-owner".into(), 3),
            response(a, 1),
        ];
        store.dispatch_batch(&mut cx, &mut ui.effects, &mut events);
        assert_eq!(store.sessions[&parent].agent["title"], "canonical");
        assert!(matches!(&events[..], [CoreEvent::HostEvent { .. },
            CoreEvent::Response { request_id, result: Ok(body), .. }]
            if request_id == "another-owner" && body["locations"][0]["seq"] == 3));
        assert!(store.route_response(&private, &Ok(Value::Null), &mut ui.core_recipients));
        assert_eq!(ui.core_recipients.roots, [second]);
        ui.core_recipients.clear();
        assert!(store.route_response(
            &private,
            &Ok(json!({"notice":{"message":"shared"}})),
            &mut ui.core_recipients
        ));
        assert_eq!(ui.core_recipients.roots, [main, second]);
        ui.core_recipients.clear();
        drop(private_inbox);
        assert!(store.route_response(&private, &Ok(Value::Null), &mut ui.core_recipients));
        assert!(ui.core_recipients.roots.is_empty());
        ui.events.push(response(private, 4));
        store.dispatch_to_readers(&mut cx, &mut ui);
        assert!(ui.events.is_empty());
        for (inbox, seq) in [(one, 1), (two, 2)] {
            let answers = inbox.take();
            assert_eq!(answers.len(), 1);
            assert_eq!(
                answers[0].result.as_ref().unwrap()["locations"][0]["seq"],
                seq
            );
        }
        // With both panes open, child deltas must never enter the parent
        // timeline, and a parent delta must not be echoed into the child.
        for (kind, payload) in [
            (
                "agent_stream",
                json!({"agentId":"agent","event":{"type":"timeline",
                "item":{"type":"assistant_message","text":"parent row"}}}),
            ),
            (
                "agent.provider_subagents.update",
                json!({"kind":"timeline",
                "parentAgentId":"agent","subagentId":"child",
                "item":{"type":"assistant_message","text":"child row"}}),
            ),
        ] {
            ui.events.push(CoreEvent::HostEvent {
                host_id: "server".into(),
                event: json!({"type":kind,"payload":payload}),
            });
            store.dispatch_to_readers(&mut cx, &mut ui);
            if kind == "agent_stream" {
                assert_eq!(ui.core_recipients.roots, [main, second]);
            } else {
                assert_eq!(ui.core_recipients.roots, [sheet]);
            }
            ui.events.clear();
            ui.core_recipients.clear();
        }
        for (key, text) in [(&child, "child row"), (&parent, "parent row")] {
            let rows = &store.sessions[key].timeline;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["item"]["text"], text);
        }
        store.set_window_visible(&mut cx, "second", false);
        assert!(
            store.sessions.contains_key(&child),
            "hidden is not destroyed"
        );
        store.release_window(&mut cx, "second");
        assert!(!store.sessions.contains_key(&child));
        store.route_readers(&parent, &mut ui.core_recipients);
        assert_eq!(ui.core_recipients.roots, [main]);
        assert!(store.sessions.contains_key(&parent));
        store.release_window(&mut cx, "main");
        assert!(store.sessions.is_empty());
        assert!(store.requests.is_empty() && store.timer_sessions.is_empty());
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn overflow_recovers_missing_rows_once_across_repeated_markers() {
        let dir = std::env::temp_dir().join(format!("psess-timeline-{}", uuid::Uuid::new_v4()));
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
        let mut store = TimelineStore::new();
        store.core = Some(core.handle());
        let key = SessionKey {
            host_id: "host".into(),
            agent_id: "agent".into(),
            subagent_id: None,
        };
        store
            .sessions
            .insert(key.clone(), ChatSession::new(key.clone(), true));
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut effects = Vec::new();
        // A shown chat subscribes; hidden sessions stay suspended.
        store.with_session(&mut cx, &mut effects, &key, |s, io| s.set_visible(io, true));
        let only_request = |store: &TimelineStore| {
            assert_eq!(store.requests.len(), 1);
            store.requests.keys().next().unwrap().clone()
        };
        let response =
            |store: &mut TimelineStore, cx: &mut Cx, effects: &mut Vec<UiEffect>, body| {
                let request_id = only_request(store);
                let mut events = vec![CoreEvent::Response {
                    host_id: "host".into(),
                    request_id,
                    result: Ok(body),
                }];
                store.dispatch_batch(cx, effects, &mut events);
            };
        let page = |seq: i64, has_newer| {
            json!({
                "epoch": "current", "hasNewer": has_newer,
                "startCursor": {"epoch": "current", "seq": seq},
                "endCursor": {"epoch": "current", "seq": seq},
                "entries": [{"seqStart": seq, "seqEnd": seq,
                    "item": {"type": "assistant_message", "messageId": seq.to_string(), "text": "row"}}],
            })
        };
        response(&mut store, &mut cx, &mut effects, json!({}));
        response(&mut store, &mut cx, &mut effects, page(1, false));
        assert!(store.requests.is_empty());

        let marker = CoreEvent::HostResync {
            host_id: "host".into(),
        };
        store.on_core_event(&mut cx, &mut effects, &marker);
        let first = only_request(&store);
        assert!(matches!(
            store.requests[&first].pending,
            Pending::Fetch {
                direction: "after",
                ..
            }
        ));
        for _ in 0..3 {
            store.on_core_event(&mut cx, &mut effects, &marker);
            assert_eq!(only_request(&store), first, "no overlapping fetch");
        }
        response(&mut store, &mut cx, &mut effects, page(2, true));
        assert_eq!(store.sessions[&key].end_cursor.as_ref().unwrap().seq, 2);
        store.flush_projections(); // end of this GUI batch; page 3 has not arrived
        assert_eq!(store.sessions[&key].timeline.last().unwrap()["seqEnd"], 2);
        assert_eq!(
            store.sessions[&key].sync_status(),
            super::super::session::SyncStatus::Pending
        );
        assert!(matches!(
            store.requests[&only_request(&store)].pending,
            Pending::Fetch {
                direction: "after",
                force_replace: false,
                ..
            }
        ));
        response(&mut store, &mut cx, &mut effects, page(3, false));
        assert_eq!(store.sessions[&key].end_cursor.as_ref().unwrap().seq, 3);
        // Markers from during the first fetch can refer to newer data; they
        // share one extra check, which can only start at the advanced cursor.
        response(
            &mut store,
            &mut cx,
            &mut effects,
            json!({"epoch": "current", "entries": []}),
        );
        assert!(store.requests.is_empty());
        let session = &store.sessions[&key];
        assert!(session.connected);
        assert_eq!(
            session
                .timeline
                .iter()
                .map(|row| row["seqEnd"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
