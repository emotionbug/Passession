//! Port of `lib/ui/client_activity.dart`: `client_heartbeat` to every connected host every
//! 15s and on focus/visibility changes (input at most every 5s), desktop OS idle sampling
//! every 5s (not on Wayland: no fabricated idle value), the attention badge count and
//! attention notifications through the platform policy. A notification the platform failed
//! to show is reported to the shell, which checks whether permission was the cause.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Local, SecondsFormat, Timelike, Utc};
use makepad_widgets::*;
use psess_gui_core::CoreEvent;
use psess_gui_platform::{
    AttentionView, NotificationRequest, PlatformAction, PlatformEvent, PlatformRequestId,
    PlatformRoute, PlatformValue,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::common::{PanelTarget, UiContext, json as j, tr};
use crate::shell::hosts;

const HEARTBEAT: f64 = 15.0;
const IDLE_POLL: f64 = 5.0;
const MOBILE: bool = cfg!(any(target_os = "android", target_os = "ios"));
const HISTORY_LIMIT: usize = 100;
pub(crate) const HISTORY: &str = "notificationHistory";
const HISTORY_STORE: &str = "prefs:notificationHistory";
pub(crate) const RULES: &str = "notificationRules";

/// Only typed state and routing identifiers are retained. In particular, titles, provider
/// output, paths, raw push payloads, and OS error strings don't belong in this store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Approval,
    Finished,
    Failed,
    Terminal,
    Quota,
    Test,
    Push,
}

impl Kind {
    pub(crate) const ATTENTION: [Self; 5] = [
        Self::Approval,
        Self::Finished,
        Self::Failed,
        Self::Terminal,
        Self::Quota,
    ];

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Approval => "approval",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Terminal => "terminal",
            Self::Quota => "quota",
            Self::Test => "test",
            Self::Push => "push",
        }
    }

    pub(crate) fn label(self) -> String {
        tr(&format!("notificationCenter.kind.{}", self.key()))
    }

    fn from_attention(terminal: bool, reason: &str) -> Self {
        if terminal {
            Self::Terminal
        } else {
            match reason {
                "permission" => Self::Approval,
                "error" => Self::Failed,
                _ => Self::Finished,
            }
        }
    }

    pub(crate) fn parse(key: &str) -> Option<Self> {
        [
            Self::Approval,
            Self::Finished,
            Self::Failed,
            Self::Terminal,
            Self::Quota,
            Self::Test,
            Self::Push,
        ]
        .into_iter()
        .find(|kind| kind.key() == key)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    NotSelected,
    Viewing,
    Filtered,
    Quiet,
    Background,
    Requested,
    Accepted,
    Opened,
    Permission,
    Unavailable,
    Failed,
}

impl Outcome {
    fn key(self) -> &'static str {
        match self {
            Self::NotSelected => "notSelected",
            Self::Viewing => "viewing",
            Self::Filtered => "filtered",
            Self::Quiet => "quiet",
            Self::Background => "background",
            Self::Requested => "requested",
            Self::Accepted => "accepted",
            Self::Opened => "opened",
            Self::Permission => "permission",
            Self::Unavailable => "unavailable",
            Self::Failed => "failed",
        }
    }
}

fn quiet_at(rules: &Value, minute: u32) -> bool {
    let quiet = &rules["quiet"];
    if quiet["enabled"] != true {
        return false;
    }
    let start = quiet["start"]
        .as_u64()
        .filter(|&m| m < 1440)
        .unwrap_or(22 * 60) as u32;
    let end = quiet["end"]
        .as_u64()
        .filter(|&m| m < 1440)
        .unwrap_or(7 * 60) as u32;
    if start <= end {
        (start..end).contains(&minute)
    } else {
        minute >= start || minute < end
    }
}

fn in_quiet_hours(rules: &Value) -> bool {
    if rules["quiet"]["enabled"] != true {
        return false;
    }
    let local = Local::now();
    quiet_at(rules, local.hour() * 60 + local.minute())
}

fn allowed_by_rules(rules: &Value, kind: Kind, host: &str, project: &str) -> bool {
    rules["kinds"][kind.key()] != false
        && rules["hosts"][host] != false
        && (project.is_empty() || rules["projects"][host][project] != false)
}

pub(crate) fn exact_host<'a>(
    state: &'a psess_gui_core::CoreState,
    id: &str,
) -> Option<hosts::Host<'a>> {
    let row = j::array(state, "hosts")
        .iter()
        .find(|row| j::text(row, "serverId") == id)?;
    Some(hosts::Host(row, state.directory(row)))
}

fn project_for<'a>(host: hosts::Host<'a>, workspace: &str) -> &'a str {
    host.workspace(workspace)
        .map_or("", |row| j::text(row, "projectId"))
}

/// Source identities must fit inside the storage bound without rewriting/truncating an ID
/// into a potentially different route.
fn identity(value: &str) -> Option<&str> {
    (!value.is_empty() && value.len() <= 256).then_some(value)
}

fn digest(key: &[u8]) -> String {
    use std::fmt::Write;
    let hash = Sha256::digest(key);
    let mut result = String::with_capacity(32);
    for byte in &hash[..16] {
        let _ = write!(result, "{byte:02x}");
    }
    result
}

/// A quota refresh is not a new warning. Rolling windows have no fixed reset;
/// cap those at one warning per threshold and UTC day without storing account IDs.
fn quota_key(server: &str, entry: &Value, window: &Value, now: i64) -> Option<String> {
    use crate::features::settings::usage_model::display_percent;
    let report = entry["id"].as_str().filter(|s| !s.is_empty())?;
    let id = window["id"].as_str().filter(|s| !s.is_empty())?;
    let used = display_percent(window, false)?;
    if used < 80.0 {
        return None;
    }
    let reset = if entry["analytics"]["windows"][id]["rolling"] == true {
        ""
    } else {
        j::text(window, "resetsAt")
    };
    let day = reset.is_empty().then_some(now.div_euclid(86_400_000));
    Some(digest(
        json!([
            "quota",
            server,
            entry["sourceId"],
            report,
            id,
            reset,
            day,
            used >= 100.0
        ])
        .to_string()
        .as_bytes(),
    ))
}

fn fingerprint(server_id: &str, kind: Kind, id: &str, reason: &str, timestamp: &str) -> String {
    digest(
        json!([server_id, kind.key(), id, reason, timestamp])
            .to_string()
            .as_bytes(),
    )
}

pub(crate) fn history(state: &psess_gui_core::CoreState) -> VecDeque<Value> {
    let mut history: VecDeque<Value> = state
        .prefs
        .get(HISTORY)
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    history.truncate(HISTORY_LIMIT);
    history
}

pub(crate) fn source_route(row: &Value) -> Option<PlatformRoute> {
    let server_id = identity(j::text(row, "host"))?.to_owned();
    if row["kind"] == Kind::Quota.key() {
        return Some(PlatformRoute::HostUsage { server_id });
    }
    if let Some(agent_id) = identity(j::text(row, "agent")) {
        return Some(PlatformRoute::Agent {
            server_id,
            agent_id: agent_id.to_owned(),
        });
    }
    if let (Some(workspace_id), Some(terminal_id)) = (
        identity(j::text(row, "workspace")),
        identity(j::text(row, "terminal")),
    ) {
        return Some(PlatformRoute::ExecutionLog {
            server_id,
            workspace_id: workspace_id.to_owned(),
            terminal_id: terminal_id.to_owned(),
        });
    }
    Some(PlatformRoute::HostNewTab { server_id })
}

#[allow(clippy::too_many_arguments)]
fn record(
    key: String,
    kind: Kind,
    outcome: Outcome,
    host: &str,
    workspace: &str,
    project: &str,
    agent: &str,
    terminal: &str,
) -> Value {
    json!({
        "key": key,
        "kind": kind.key(),
        "outcome": outcome.key(),
        "at": Utc::now().timestamp_millis(),
        "host": identity(host),
        "workspace": identity(workspace),
        "project": identity(project),
        "agent": identity(agent),
        "terminal": identity(terminal)
    })
}

#[derive(Debug, Clone, Default)]
enum AlertCommand {
    #[default]
    None,
    Test,
    Clear,
}

pub(crate) fn test_notification() {
    Cx::post_action(AlertCommand::Test);
}

pub(crate) fn clear_history() {
    Cx::post_action(AlertCommand::Clear);
}

pub struct Activity {
    last_activity: SystemTime,
    visibility_changed: SystemTime,
    last_immediate: Option<Instant>,
    visible: bool,
    foreground: bool,
    target: Option<Rc<PanelTarget>>,
    heartbeat: Timer,
    idle_poll: Timer,
    idle_request: Option<PlatformRequestId>,
    idle_supported: bool,
    badge: Option<u32>,
    /// Alerts the platform has not answered yet; key refers only to bounded history metadata.
    notify_requests: HashMap<PlatformRequestId, (String, Kind)>,
    test_permission: Option<(PlatformRequestId, String)>,
    /// Independent of clearing the visible history.
    recently_seen: VecDeque<(String, i64)>,
    history: VecDeque<Value>,
    history_ready: bool,
    history_dirty: bool,
    /// A notification failed since the shell last asked.
    notify_failed: bool,
    started: bool,
}

impl Default for Activity {
    fn default() -> Self {
        Self {
            last_activity: SystemTime::now(),
            visibility_changed: SystemTime::now(),
            last_immediate: None,
            visible: true,
            foreground: true,
            target: None,
            heartbeat: Timer::empty(),
            idle_poll: Timer::empty(),
            idle_request: None,
            idle_supported: !cfg!(any(target_os = "android", target_os = "ios"))
                && std::env::var("XDG_SESSION_TYPE").map_or(true, |v| v != "wayland"),
            badge: None,
            notify_requests: HashMap::new(),
            test_permission: None,
            recently_seen: VecDeque::new(),
            history: VecDeque::new(),
            history_ready: false,
            history_dirty: false,
            notify_failed: false,
            started: false,
        }
    }
}

fn iso(time: SystemTime) -> String {
    DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Millis, true)
}

impl Activity {
    fn start(&mut self, cx: &mut Cx) {
        if self.started {
            return;
        }
        self.started = true;
        self.heartbeat = cx.start_interval(HEARTBEAT);
        if self.idle_supported && crate::shell::platform::desktop_host() {
            self.idle_poll = cx.start_interval(IDLE_POLL);
        }
    }

    /// `updateView`: the focused tab and app visibility.
    pub fn update_view(&mut self, ui: &UiContext, target: Option<&Rc<PanelTarget>>, visible: bool) {
        let same_target = match (self.target.as_ref(), target) {
            (Some(old), Some(new)) => {
                Rc::ptr_eq(old, new)
                    || (old.server_id == new.server_id
                        && old.workspace_id == new.workspace_id
                        && old.kind == new.kind
                        && old.id.as_deref().unwrap_or("") == new.id.as_deref().unwrap_or(""))
            }
            (None, None) => true,
            _ => false,
        };
        if self.visible == visible && same_target {
            return;
        }
        let visibility_changed = self.visible != visible;
        self.visible = visible;
        self.target = target.cloned();
        if !self.foreground {
            // Pause already published appVisible=false. A later focus loss
            // or tab change does not change what the daemon sees.
            return;
        }
        if visibility_changed {
            self.visibility_changed = SystemTime::now();
            if !visible {
                super::sheets::inbox::checkpoint_on_leave(ui);
            } else {
                // Platforms may reset the badge while the app is away.
                self.badge = None;
            }
        }
        self.last_activity = SystemTime::now();
        self.last_immediate = Some(Instant::now());
        self.send_all(ui);
    }

    /// `recordInput` from pointer and key events.
    pub fn record_input(&mut self, ui: &UiContext) {
        self.last_activity = SystemTime::now();
        if self
            .last_immediate
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
        {
            self.last_immediate = Some(Instant::now());
            self.send_all(ui);
        }
    }

    fn send(&self, ui: &UiContext, server_id: &str) {
        let visible = self.visible && self.foreground;
        let focused = visible
            && self
                .target
                .as_ref()
                .is_some_and(|t| t.server_id == server_id);
        let kind = self.target.as_ref().map(|t| t.kind.as_str());
        let id = self.target.as_ref().and_then(|t| t.id.as_deref());
        ui.core.notify(
            server_id,
            json!({
                "type": "client_heartbeat",
                "deviceType": if MOBILE { "mobile" } else { "web" },
                "focusedAgentId": if focused && kind == Some("agent") { id } else { None },
                "focusedTerminalId": if focused && matches!(kind, Some("execution_log" | "terminal")) { id } else { None },
                "lastActivityAt": iso(self.last_activity),
                "appVisible": visible,
                "appVisibilityChangedAt": iso(self.visibility_changed),
            }),
        );
    }

    fn send_all(&mut self, ui: &UiContext) {
        for host in hosts::hosts(&ui.state) {
            if host.connected() {
                self.send(ui, host.server_id());
            }
        }
        if self.badge.is_none() {
            self.update_badge(ui);
        }
    }

    /// The app badge on every platform: sessions requiring attention, kept current so a tap on
    /// one notification never clears the count of others still waiting.
    fn update_badge(&mut self, ui: &UiContext) {
        let hosts = hosts::hosts(&ui.state);
        let agents = hosts.iter().flat_map(hosts::Host::agents);
        let count = psess_gui_platform::notification_policy::attention_badge_count(agents);
        if self.badge == Some(count) {
            return;
        }
        if let Some(platform) = psess_gui_platform::platform() {
            platform.set_badge_count(count);
            self.badge = Some(count);
        }
    }

    pub fn handle_event(&mut self, cx: &mut Cx, event: &Event, ui: &UiContext) {
        self.start(cx);
        if !self.history_ready && ui.state["initialized"] == true {
            self.history_ready = true;
            let remaining = HISTORY_LIMIT.saturating_sub(self.history.len());
            let loaded = history(&ui.state);
            self.recently_seen.extend(
                loaded
                    .iter()
                    .take(remaining)
                    .filter(|row| {
                        Kind::parse(j::text(row, "kind"))
                            .is_some_and(|kind| Kind::ATTENTION.contains(&kind))
                    })
                    .map(|row| {
                        (
                            j::text(row, "key").to_owned(),
                            row["at"].as_i64().unwrap_or_default(),
                        )
                    }),
            );
            self.history.extend(loaded.into_iter().take(remaining));
        }
        if MOBILE {
            let foreground = match event {
                Event::Foreground | Event::Resume => true,
                Event::Background | Event::Pause => false,
                _ => self.foreground,
            };
            if foreground != self.foreground {
                self.foreground = foreground;
                if self.visible {
                    self.visibility_changed = SystemTime::now();
                    if foreground {
                        self.badge = None;
                    } else {
                        super::sheets::inbox::checkpoint_on_leave(ui);
                    }
                    // Queue the heartbeat before the shell pauses mobile networking.
                    self.send_all(ui);
                }
            }
        }
        if self.heartbeat.is_event(event).is_some() {
            self.send_all(ui);
        }
        if self.idle_poll.is_event(event).is_some() && self.idle_request.is_none() {
            self.idle_request = psess_gui_platform::platform().map(|p| p.idle_milliseconds());
        }
        match event {
            Event::MouseDown(_)
            | Event::TouchUpdate(_)
            | Event::TextHandle(_)
            | Event::Scroll(_)
            | Event::KeyDown(_) => self.record_input(ui),
            Event::Actions(actions) => {
                for action in actions
                    .iter()
                    .filter_map(|a| a.downcast_ref::<AlertCommand>())
                {
                    match action {
                        AlertCommand::Test => self.test(),
                        AlertCommand::Clear => {
                            self.history.clear();
                            self.history_dirty = true;
                        }
                        AlertCommand::None => {}
                    }
                }
                for action in crate::shell::platform::actions(actions) {
                    let (request, result) = match action {
                        PlatformAction::Completed { request, result } => (request, result),
                        PlatformAction::Event(PlatformEvent::NotificationFailure) => {
                            self.observe(record(
                                uuid::Uuid::new_v4().to_string(),
                                Kind::Push,
                                Outcome::Failed,
                                "",
                                "",
                                "",
                                "",
                                "",
                            ));
                            continue;
                        }
                        PlatformAction::Event(PlatformEvent::LocalNotificationOpened(key)) => {
                            self.set_outcome(&key, Outcome::Opened);
                            continue;
                        }
                        PlatformAction::Event(PlatformEvent::PushNotificationOpened {
                            id,
                            data,
                        }) => {
                            self.record_push(ui, &id, &data);
                            continue;
                        }
                        _ => continue,
                    };
                    if self
                        .test_permission
                        .as_ref()
                        .is_some_and(|(id, _)| *id == request)
                    {
                        let (_, key) = self.test_permission.take().unwrap();
                        match result {
                            Ok(PlatformValue::Permission(permission)) if permission.allowed() => {
                                let id =
                                    psess_gui_platform::notification_policy::notification_id(&key);
                                self.submit(
                                    key,
                                    Kind::Test,
                                    NotificationRequest {
                                        id,
                                        title: "Passession".to_string(),
                                        body: Some(tr("settings.notifications.testHint")),
                                        data: Default::default(),
                                        event_key: None,
                                        sound: None,
                                    },
                                );
                            }
                            Ok(PlatformValue::Permission(_)) => {
                                self.set_outcome(&key, Outcome::Permission)
                            }
                            _ => self.set_outcome(&key, Outcome::Failed),
                        }
                        continue;
                    }
                    if let Some((key, kind)) = self.notify_requests.remove(&request) {
                        let outcome = match result {
                            Ok(_) => Outcome::Accepted,
                            Err(error) => {
                                self.notify_failed |= kind != Kind::Test;
                                if error.code == "notification_permission" {
                                    Outcome::Permission
                                } else {
                                    Outcome::Failed
                                }
                            }
                        };
                        self.set_outcome(&key, outcome);
                        continue;
                    }
                    if Some(request) != self.idle_request {
                        continue;
                    }
                    self.idle_request = None;
                    match result {
                        Ok(PlatformValue::IdleMilliseconds(ms)) => {
                            let system = SystemTime::now() - Duration::from_millis(ms);
                            if system > self.last_activity {
                                self.last_activity = system;
                            }
                        }
                        _ => {
                            cx.stop_timer(self.idle_poll);
                            self.idle_supported = false;
                        }
                    }
                }
            }
            _ => {}
        }
        for core_event in &ui.events {
            match core_event {
                CoreEvent::Connected { host_id, .. } => self.send(ui, host_id),
                CoreEvent::HostEvent { host_id, event } => {
                    let kind = j::text(event, "type");
                    if kind == "agent_attention_required" || kind == "terminal_attention_required" {
                        self.notify(ui, host_id, event);
                    } else if kind == "usage.list_reports.update" {
                        self.quota(ui, host_id, &event["payload"]["report"]);
                    }
                }
                _ => {}
            }
        }
        if self.history_ready && std::mem::take(&mut self.history_dirty) {
            ui.core.save_state(
                HISTORY_STORE,
                Value::Array(self.history.iter().cloned().collect()),
            );
        }
        // A streamed token, reply or latency sample cannot change the badge.
        if !ui.state_delta.directories.is_empty() || ui.state_delta.sections.contains("hostSet") {
            self.update_badge(ui);
        }
    }

    /// Whether a notification failed since the last call.
    pub fn take_notify_failure(&mut self) -> bool {
        std::mem::take(&mut self.notify_failed)
    }

    fn is_new(&mut self, key: &str, at: i64, timestamped: bool) -> bool {
        if self.recently_seen.iter().any(|(seen, recorded)| {
            seen == key && (timestamped || at.saturating_sub(*recorded) <= 2_000)
        }) {
            return false;
        }
        self.recently_seen.push_front((key.to_owned(), at));
        self.recently_seen.truncate(HISTORY_LIMIT);
        true
    }

    fn observe(&mut self, entry: Value) {
        self.history.push_front(entry);
        self.history.truncate(HISTORY_LIMIT);
        self.history_dirty = true;
    }

    fn set_outcome(&mut self, key: &str, outcome: Outcome) {
        // A system click can arrive before the asynchronous delivery receipt.
        if let Some(entry) = self.history.iter_mut().find(|entry| entry["key"] == key)
            && entry["outcome"] != Outcome::Opened.key()
        {
            entry["outcome"] = outcome.key().into();
            self.history_dirty = true;
        }
    }

    fn submit(&mut self, key: String, kind: Kind, mut request: NotificationRequest) {
        if let Some(platform) = psess_gui_platform::platform()
            && self.notify_requests.len() < HISTORY_LIMIT
        {
            request
                .data
                .insert("paseoDelivery".into(), key.as_str().into());
            self.notify_requests
                .insert(platform.notify(request), (key, kind));
        } else {
            self.set_outcome(&key, Outcome::Unavailable);
        }
    }

    fn test(&mut self) {
        if self.test_permission.is_some()
            || self
                .notify_requests
                .values()
                .any(|(_, kind)| *kind == Kind::Test)
        {
            return;
        }
        let key = uuid::Uuid::new_v4().to_string();
        self.observe(record(
            key.clone(),
            Kind::Test,
            Outcome::Requested,
            "",
            "",
            "",
            "",
            "",
        ));
        if let Some(platform) = psess_gui_platform::platform() {
            self.test_permission = Some((platform.notification_permission_status(), key));
        } else {
            self.set_outcome(&key, Outcome::Unavailable);
        }
    }

    fn record_push(
        &mut self,
        ui: &UiContext,
        delivery_id: &str,
        data: &serde_json::Map<String, Value>,
    ) {
        let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or("");
        let host_id = text("serverId");
        let agent = text("agentId");
        let terminal = text("terminalId");
        let workspace = text("workspaceId");
        let reason = text("reason");
        let timestamp = text("attentionAt");
        let event_id = if terminal.is_empty() { agent } else { terminal };
        let kind = if event_id.is_empty() {
            Kind::Push
        } else {
            Kind::from_attention(!terminal.is_empty(), reason)
        };
        let key = if timestamp.is_empty() || event_id.is_empty() {
            digest(delivery_id.as_bytes())
        } else {
            fingerprint(host_id, kind, event_id, reason, timestamp)
        };
        let project =
            exact_host(&ui.state, host_id).map_or("", |host| project_for(host, workspace));
        if self.history.iter().any(|row| row["key"] == key) {
            self.set_outcome(&key, Outcome::Opened);
        } else if self.is_new(&key, Utc::now().timestamp_millis(), true) {
            self.observe(record(
                key,
                kind,
                Outcome::Opened,
                host_id,
                workspace,
                project,
                agent,
                terminal,
            ));
        }
    }

    fn quota(&mut self, ui: &UiContext, server: &str, entry: &Value) {
        use crate::features::settings::usage_model;
        let now = Utc::now().timestamp_millis();
        if entry["report"]["status"] != "available" || usage_model::stale_snapshot(entry, now) {
            return;
        }
        let rules = &ui.preferences()[RULES];
        for window in j::array(&entry["report"], "windows") {
            let Some(notice) = usage_model::window_notice(entry, window, false) else {
                continue;
            };
            let Some(key) = quota_key(server, entry, window, now) else {
                continue;
            };
            if !self.is_new(&key, now, true) {
                continue;
            }
            let kind = Kind::Quota;
            let outcome = if !self.foreground {
                Outcome::Background
            } else if !allowed_by_rules(rules, kind, server, "") {
                Outcome::Filtered
            } else if in_quiet_hours(rules) {
                Outcome::Quiet
            } else {
                Outcome::Requested
            };
            self.observe(record(key.clone(), kind, outcome, server, "", "", "", ""));
            if outcome == Outcome::Requested {
                let title = kind.label();
                let label =
                    usage_model::usage_label(j::text(window, "id"), j::text(window, "label"));
                let mut data = serde_json::Map::new();
                data.insert("serverId".into(), server.into());
                data.insert("destination".into(), "usage".into());
                data.insert("paseoLocal".into(), true.into());
                self.submit(
                    key.clone(),
                    kind,
                    NotificationRequest {
                        id: psess_gui_platform::notification_policy::notification_id(&key),
                        title,
                        body: Some(format!(
                            "{} · {label} · {notice}",
                            usage_model::report_labels(entry).0
                        )),
                        data,
                        event_key: Some(key),
                        sound: None,
                    },
                );
            }
        }
    }

    fn notify(&mut self, ui: &UiContext, server_id: &str, event: &Value) {
        let terminal_event = event["type"] == "terminal_attention_required";
        let payload = &event["payload"];
        let agent = j::text(payload, "agentId");
        let terminal = j::text(payload, "terminalId");
        let Some(id) = identity(if terminal_event { terminal } else { agent }) else {
            return;
        };
        let reason = j::text(payload, "reason");
        let timestamp = j::text(payload, "timestamp");
        let kind = Kind::from_attention(terminal_event, reason);
        let stable_key = fingerprint(server_id, kind, id, reason, timestamp);
        let now = Utc::now().timestamp_millis();
        if !self.is_new(&stable_key, now, !timestamp.is_empty()) {
            return;
        }
        let delivery_key = if timestamp.is_empty() {
            format!("{stable_key}:{now}")
        } else {
            stable_key
        };
        let workspace = if terminal_event {
            j::text(payload, "workspaceId")
        } else {
            j::text(&payload["notification"]["data"], "workspaceId")
        };
        let host = exact_host(&ui.state, server_id);
        let workspace = if workspace.is_empty() {
            host.and_then(|host| host.agent(agent))
                .map_or("", |row| j::text(row, "workspaceId"))
        } else {
            workspace
        };
        let project = host.map_or("", |host| project_for(host, workspace));
        let viewing = self.visible
            && self.target.as_ref().is_some_and(|target| {
                target.server_id == server_id
                    && target.id.as_deref() == Some(id)
                    && if terminal_event {
                        matches!(target.kind.as_str(), "terminal" | "execution_log")
                    } else {
                        target.kind == "agent"
                    }
            });
        let rules = &ui.preferences()[RULES];
        let outcome = if viewing && self.foreground {
            Outcome::Viewing
        } else if payload["shouldNotify"] != true {
            Outcome::NotSelected
        } else if !self.foreground {
            Outcome::Background
        } else if !allowed_by_rules(rules, kind, server_id, project) {
            Outcome::Filtered
        } else if in_quiet_hours(rules) {
            Outcome::Quiet
        } else {
            Outcome::Requested
        };
        self.observe(record(
            delivery_key.clone(),
            kind,
            outcome,
            server_id,
            workspace,
            project,
            agent,
            terminal,
        ));
        if outcome != Outcome::Requested {
            return;
        }
        let labels = psess_gui_platform::notification_policy::NotificationLabels {
            approval_requested: tr("shell.notifications.approvalRequested"),
            session_finished: tr("shell.notifications.sessionFinished"),
            session_failed: tr("shell.notifications.sessionFailed"),
        };
        if let Some(mut request) = psess_gui_platform::notification_policy::attention_notification(
            server_id,
            event,
            &AttentionView::default(),
            &labels,
        ) {
            // Don't let daemon presentation extras change the authoritative route, or keep raw
            // titles and bodies in the platform's event-key cache. Old terminal events lacked
            // a timestamp; history only deduplicates those against a short replay window.
            request.data.insert("serverId".into(), server_id.into());
            request.data.remove(if terminal_event {
                "agentId"
            } else {
                "terminalId"
            });
            request.data.insert(
                if terminal_event {
                    "terminalId"
                } else {
                    "agentId"
                }
                .into(),
                id.into(),
            );
            request.data.insert("workspaceId".into(), workspace.into());
            request.data.insert("paseoLocal".into(), true.into());
            request.id = psess_gui_platform::notification_policy::notification_id(&delivery_key);
            request.event_key = Some(delivery_key.clone());
            self.submit(delivery_key, kind, request);
        } else {
            self.set_outcome(&delivery_key, Outcome::Unavailable);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_center_quiet_hours_wrap_and_rules_are_host_scoped() {
        let rules = json!({"quiet":{"enabled":true,"start":1320,"end":420},
            "projects":{"a":{"p":false}}, "kinds":{"quota":false}});
        assert!(quiet_at(&rules, 1320) && quiet_at(&rules, 419));
        assert!(!quiet_at(&rules, 420) && !quiet_at(&rules, 1319));
        assert!(!allowed_by_rules(&rules, Kind::Finished, "a", "p"));
        assert!(allowed_by_rules(&rules, Kind::Approval, "b", "p"));
        assert!(!allowed_by_rules(&rules, Kind::Quota, "b", ""));
    }

    #[test]
    fn notification_center_restores_json_history_and_late_receipts_do_not_overwrite_taps() {
        let mut activity = Activity::default();
        activity.observe(record(
            "key".into(),
            Kind::Approval,
            Outcome::Requested,
            "host",
            "ws",
            "project",
            "agent",
            "",
        ));
        activity.set_outcome("key", Outcome::Opened);
        activity.set_outcome("key", Outcome::Accepted);
        let mut state = psess_gui_core::CoreState::default();
        std::sync::Arc::make_mut(&mut state.prefs).insert(
            HISTORY.to_string(),
            json!(json!(activity.history).to_string()),
        );
        let restored = history(&state);
        assert_eq!(restored[0]["outcome"], "opened");
        assert!(
            matches!(source_route(&restored[0]),Some(PlatformRoute::Agent{server_id,agent_id}) if server_id == "host" && agent_id == "agent")
        );
    }

    #[test]
    fn notification_center_quota_refresh_dedupes_until_reset_or_exhaustion() {
        let report = json!({"id":"private-account", "sourceId":"omp"});
        let mut window = json!({"id":"weekly","resetsAt":"2026-10-01T00:00:00Z","usedPct":82});
        let key = quota_key("a", &report, &window, 0).unwrap();
        window["usedPct"] = json!(97);
        assert_eq!(
            quota_key("a", &report, &window, 1).as_deref(),
            Some(key.as_str())
        );
        assert_ne!(quota_key("b", &report, &window, 1).unwrap(), key);
        window["usedPct"] = json!(100);
        assert_ne!(quota_key("a", &report, &window, 1).unwrap(), key);
        window["usedPct"] = json!(82);
        window["resetsAt"] = json!("2026-10-08T00:00:00Z");
        assert_ne!(quota_key("a", &report, &window, 1).unwrap(), key);
    }
}
