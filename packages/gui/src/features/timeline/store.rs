//! Module-level replicas survive hidden tabs without retaining daemon viewers.
//! Each mounted view contributes visibility; the last hidden view starts the
//! session's subscription grace period. The app routes core batches, worker
//! wakes and owned timer events here before widget dispatch.

use super::composer_bridge;
use super::json::*;
use super::session::{ChatSession, Io, Pending, RequestRoute, SessionKey};
use crate::common::{UiContext, UiEffect};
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

/// `(host, parent agent, provider subagent)`.
type SubagentKey = (String, String, String);

struct SessionView {
    key: SessionKey,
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
    windows: HashMap<String, bool>,
    /// provider-store.ts `hiddenFromTrack`: finished provider subagents that
    /// "Delete finished subagents" could only hide, because their daemon lacks
    /// `providerSubagentDelete`. App-wide for this app session; a later
    /// `running` descriptor for the child (it ran again) brings it back.
    hidden_subagents: HashSet<SubagentKey>,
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
            windows: HashMap::new(),
            hidden_subagents: HashSet::new(),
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
        let descriptors = self
            .sessions
            .get(&parent)
            .map(|s| s.subagents.as_slice())
            .unwrap_or_default();
        for id in ids {
            let running = descriptors
                .iter()
                .any(|d| get(d, "id") == id && get(d, "status") == "running");
            if !running {
                self.hidden_subagents.insert((
                    host_id.to_owned(),
                    parent_agent_id.to_owned(),
                    id.to_owned(),
                ));
            }
        }
    }

    pub fn subagent_hidden(&self, host_id: &str, parent_agent_id: &str, id: &str) -> bool {
        // Borrowed lookup without building an owned key per row.
        self.hidden_subagents
            .iter()
            .any(|(h, p, s)| h == host_id && p == parent_agent_id && s == id)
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
    fn note_subagent_list(&mut self, host_id: &str, parent_agent_id: &str, body: &Value) {
        for child in list(get(body, "subagents")) {
            self.unhide_if_running(host_id, parent_agent_id, child);
        }
    }

    fn unhide_if_running(&mut self, host_id: &str, parent_agent_id: &str, child: &Value) {
        if get(child, "status") == "running" && !self.hidden_subagents.is_empty() {
            let id = str_of(get(child, "id"));
            self.hidden_subagents
                .retain(|(h, p, s)| !(h == host_id && p == parent_agent_id && s == id));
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
        let core = self.core.clone()?;
        let server_info = self.server_info(&key.host_id);
        let create_handoff = !key.is_subagent()
            && composer_bridge::create_handoff_active(&key.host_id, &key.agent_id);
        let session = self.sessions.get_mut(key)?;
        let projection_pending = session.projection_pending();
        let mut io = Io {
            cx,
            core: &core,
            server_info: &server_info,
            requests: &mut self.requests,
            timer_sessions: &mut self.timer_sessions,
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
            // Wake presenters after a store-owned tick without delivering the raw
            // timer to them. The retry may publish a new snapshot/loading status.
            makepad_widgets::SignalToUI::set_ui_signal();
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
        self.views.insert(
            view,
            SessionView {
                key: key.clone(),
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
            && self.views.values().any(|view| {
                view.key == *key
                    && view.visible
                    && self.windows.get(&view.window_id).copied().unwrap_or(true)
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
        let held = self
            .views
            .values()
            .any(|view| view.key == *key && view.holds_history);
        if let Some(session) = self.sessions.get_mut(key) {
            let version = session.version;
            session.hold_history(held);
            if session.version != version {
                // The last reader can release its hold after layout, outside
                // core dispatch. Other panes must also retire the old snapshot.
                makepad_widgets::SignalToUI::set_ui_signal();
            }
        }
    }

    pub fn release_view(&mut self, cx: &mut Cx, view: u64) {
        let Some(view) = self.views.remove(&view) else {
            return;
        };
        self.release_unviewed(cx, &view.key);
    }

    fn release_unviewed(&mut self, cx: &mut Cx, key: &SessionKey) {
        if self.views.values().any(|view| view.key == *key) {
            self.refresh_visibility(cx, &mut Vec::new(), key);
            self.refresh_history_hold(key);
        } else {
            self.release(cx, key);
        }
    }

    fn release_window_session(&mut self, cx: &mut Cx, window: &str, key: &SessionKey) {
        self.views
            .retain(|_, view| view.window_id != window || view.key != *key);
        self.release_unviewed(cx, key);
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
                let subscription = ty.starts_with("subscription.");
                let keys: Vec<_> = self
                    .sessions
                    .iter()
                    .filter(|(key, session)| {
                        key.host_id == *host_id && (subscription || session.wants(event))
                    })
                    .map(|(key, _)| key.clone())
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
            CoreEvent::Response {
                request_id, result, ..
            } => {
                let Some(route) = self.requests.remove(request_id) else {
                    return;
                };
                // Domain rejections (accepted:false, error, success:false) are failures.
                let result = match result {
                    Ok(payload) => match response_error(payload, &route.request_type) {
                        Some(error) => Err(error),
                        None => Ok(payload.clone()),
                    },
                    Err(error) => Err(error.clone()),
                };
                let key = route.key.clone();
                if matches!(route.pending, Pending::Subagents)
                    && let Ok(body) = &result
                {
                    self.note_subagent_list(&key.host_id, &key.agent_id, body);
                }
                self.with_session(cx, effects, &key, |s, io| match route.pending {
                    Pending::Membership { generation } => {
                        s.on_membership_response(io, request_id, generation, result)
                    }
                    Pending::Fetch {
                        direction,
                        force_replace,
                        generation,
                    } => s.on_fetch(io, request_id, direction, force_replace, generation, result),
                    Pending::Subagents => s.on_subagents(result),
                    Pending::Action(kind) => s.on_action(kind, result),
                });
            }
            CoreEvent::State { .. } | CoreEvent::Error { .. } => {}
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
        if self.hidden_subagents.iter().any(|(h, _, _)| h == previous) {
            self.hidden_subagents = std::mem::take(&mut self.hidden_subagents)
                .into_iter()
                .map(|(h, p, s)| (if h == previous { next.to_owned() } else { h }, p, s))
                .collect();
        }
        let moved: Vec<SessionKey> = self.keys_for_host(previous);
        for key in moved {
            if let Some(mut session) = self.sessions.remove(&key) {
                let mut next_key = key.clone();
                next_key.host_id = next.to_owned();
                session.key = next_key.clone();
                if let Some(replaced) = self.sessions.get(&next_key) {
                    for timer in replaced.timers() {
                        self.timer_sessions.remove(&timer.0);
                        cx.stop_timer(timer);
                    }
                }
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
        let mut effects = std::mem::take(&mut ui.effects);
        let mut image_responses = Vec::new();
        for core_event in ui.events.iter() {
            if let CoreEvent::Response {
                request_id, result, ..
            } = core_event
                && super::images::owns(request_id)
            {
                image_responses.push((request_id.clone(), result.clone().map_err(|e| e.message)));
                continue;
            }
            store.on_core_event(cx, &mut effects, core_event);
        }
        super::images::handle_event(cx, event, &image_responses);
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
                        store.with_session(cx, &mut effects, &key, |s, io| {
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
        // Notices from action results surface as the panel toast; sync
        // failures stay in the callout. Nothing else is pushed globally.
        ui.effects = effects;
    });
}

/// Shell lifecycle, independent of keyboard focus: tray/dormant windows do not
/// contribute viewers. Native minimized visibility is not exposed by Makepad.
pub fn set_window_visible(cx: &mut Cx, window: &str, visible: bool) {
    with_store(|store| store.set_window_visible(cx, window, visible));
}

/// Shell hook: a chat tab closed.
pub fn release_session(cx: &mut Cx, ui: &UiContext, host_id: &str, agent_id: &str) {
    let key = SessionKey {
        host_id: host_id.to_owned(),
        agent_id: agent_id.to_owned(),
        subagent_id: None,
    };
    with_store(|store| store.release_window_session(cx, &ui.window_id, &key));
}

/// Shell hook: a provider-subagent tab closed.
pub fn release_subagent(
    cx: &mut Cx,
    ui: &UiContext,
    host_id: &str,
    parent_agent_id: &str,
    subagent_id: &str,
) {
    let key = SessionKey {
        host_id: host_id.to_owned(),
        agent_id: parent_agent_id.to_owned(),
        subagent_id: Some(subagent_id.to_owned()),
    };
    with_store(|store| store.release_window_session(cx, &ui.window_id, &key));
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
        store.note_subagent_list("host", "parent", &json!({"subagents": [
            {"id": "a", "status": "completed"}, {"id": "b", "status": "failed"}, {"id": "c", "status": "running"},
        ]}));
        assert!(store.subagent_hidden("host", "parent", "a"));
        assert!(store.subagent_hidden("host", "parent", "b"));

        store.note_subagent_update("host", &upsert("parent", "a", "running"));
        assert!(!store.subagent_hidden("host", "parent", "a"));
        store.note_subagent_list(
            "host",
            "parent",
            &json!({"subagents": [{"id": "b", "status": "running"}]}),
        );
        assert!(!store.subagent_hidden("host", "parent", "b"));
    }

    #[test]
    fn hidden_provider_subagents_follow_a_rekeyed_host() {
        let mut store = TimelineStore::new();
        store.hide_subagents("address", "parent", ["a"]);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        store.remap_host(&mut cx, &json!({"type": "host.identity_changed", "payload": {"previousHostId": "address", "hostId": "server"}}));
        assert!(store.subagent_hidden("server", "parent", "a"));
        assert!(!store.subagent_hidden("address", "parent", "a"));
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
                store.on_core_event(
                    cx,
                    effects,
                    &CoreEvent::Response {
                        host_id: "host".into(),
                        request_id,
                        result: Ok(body),
                    },
                );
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
