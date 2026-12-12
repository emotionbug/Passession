//! Which daemon attention events become OS notifications (original
//! ui/client_activity.dart `_notify` and `_updateBadge`).

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone)]
pub struct NotificationRequest {
    pub id: i32,
    pub title: String,
    pub body: Option<String>,
    /// Click payload; routed through `PlatformRoute::from_notification_data`.
    pub data: Map<String, Value>,
    /// Deduplicates deliveries of the same event (bounded to 512 keys).
    pub event_key: Option<String>,
    /// `None` uses the desktop "play sound" setting (always sound on mobile).
    pub sound: Option<bool>,
}

/// What the focused window currently shows.
#[derive(Debug, Clone, Default)]
pub struct AttentionView {
    pub visible: bool,
    pub server_id: Option<String>,
    /// `"agent"` or `"execution_log"`.
    pub kind: Option<String>,
    pub id: Option<String>,
}

impl AttentionView {
    fn shows(&self, server_id: &str, kind: &str, id: &str) -> bool {
        self.visible
            && self.server_id.as_deref() == Some(server_id)
            && self.kind.as_deref() == Some(kind)
            && self.id.as_deref() == Some(id)
    }
}

fn text<'a>(map: &'a Value, key: &str) -> &'a str {
    map.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Localized titles for attention events whose payload carries none.
#[derive(Debug, Clone)]
pub struct NotificationLabels {
    pub approval_requested: String,
    pub session_finished: String,
    pub session_failed: String,
}

impl Default for NotificationLabels {
    fn default() -> Self {
        Self {
            approval_requested: "Approval requested".into(),
            session_finished: "Session finished".into(),
            session_failed: "Session failed".into(),
        }
    }
}

/// Maps an `agent_attention_required` / `terminal_attention_required` host
/// event to a notification, or `None` when it must not notify. A failed session notifies
/// too (the attention badge already counts it), with its error as the body.
pub fn attention_notification(
    server_id: &str,
    event: &Value,
    view: &AttentionView,
    labels: &NotificationLabels,
) -> Option<NotificationRequest> {
    let kind = text(event, "type");
    let payload = event.get("payload").filter(|p| p.is_object())?;
    if payload.get("shouldNotify") != Some(&Value::Bool(true)) {
        return None;
    }
    let empty = Value::Object(Map::new());
    let (title, body, data, event_key) = match kind {
        "agent_attention_required" => {
            let agent_id = text(payload, "agentId");
            let reason = payload.get("reason").cloned().unwrap_or(Value::Null);
            if view.shows(server_id, "agent", agent_id) {
                return None;
            }
            let notification = payload
                .get("notification")
                .filter(|n| n.is_object())
                .unwrap_or(&empty);
            let fallback = if reason == "permission" {
                &labels.approval_requested
            } else if reason == "error" {
                &labels.session_failed
            } else {
                &labels.session_finished
            };
            let title = notification
                .get("title")
                .and_then(Value::as_str)
                .filter(|t| !t.trim().is_empty())
                .unwrap_or(fallback)
                .to_owned();
            let mut body = text(notification, "body").to_owned();
            if body.is_empty() && reason == "error" {
                body = [
                    text(payload, "lastError"),
                    text(payload, "error"),
                    text(payload, "message"),
                ]
                .into_iter()
                .find(|t| !t.trim().is_empty())
                .unwrap_or("")
                .to_owned();
            }
            let mut data = Map::new();
            data.insert("serverId".into(), server_id.into());
            data.insert("agentId".into(), agent_id.into());
            data.insert("reason".into(), reason.clone());
            if let Some(Value::Object(extra)) = notification.get("data") {
                for (key, value) in extra {
                    data.insert(key.clone(), value.clone());
                }
            }
            let key = json!([
                server_id,
                agent_id,
                reason,
                payload.get("timestamp").cloned().unwrap_or(Value::Null)
            ]);
            (title, body, data, key.to_string())
        }
        "terminal_attention_required" => {
            let terminal_id = text(payload, "terminalId");
            if view.shows(server_id, "execution_log", terminal_id) {
                return None;
            }
            let title = text(payload, "title").to_owned();
            let body = text(payload, "body").to_owned();
            let mut data = Map::new();
            let payload_server = payload
                .get("serverId")
                .and_then(Value::as_str)
                .unwrap_or(server_id);
            data.insert("serverId".into(), payload_server.into());
            data.insert("terminalId".into(), terminal_id.into());
            data.insert(
                "cwd".into(),
                payload.get("cwd").cloned().unwrap_or(Value::Null),
            );
            if let Some(workspace) = payload.get("workspaceId").filter(|v| !v.is_null()) {
                data.insert("workspaceId".into(), workspace.clone());
            }
            let key = json!([
                server_id,
                terminal_id,
                payload.get("reason").cloned().unwrap_or(Value::Null),
                title,
                body
            ]);
            (title, body, data, key.to_string())
        }
        _ => return None,
    };
    Some(NotificationRequest {
        id: notification_id(&event_key),
        title,
        body: Some(body),
        data,
        event_key: Some(event_key),
        sound: None,
    })
}

/// Only a token pair for the current device may be advertised on reconnect.
/// A permission change or FCM refresh can arrive during the Expo request.
#[cfg(any(target_os = "android", target_os = "ios", test))]
#[derive(Default)]
pub(crate) enum PushRegistration {
    #[default]
    Disabled,
    Pending,
    Exchanging,
    Registered {
        device: String,
        expo: String,
    },
}

#[cfg(any(target_os = "android", target_os = "ios", test))]
impl PushRegistration {
    pub(crate) fn permission(&mut self, allowed: bool) {
        if !allowed {
            *self = Self::Disabled;
        } else if matches!(self, Self::Disabled) {
            *self = Self::Pending;
        }
    }

    #[cfg(any(target_os = "android", test))]
    pub(crate) fn refreshed(&mut self) {
        if !matches!(self, Self::Disabled) {
            *self = Self::Pending;
        }
    }

    pub(crate) fn begin_exchange(&mut self, device_token: &str) -> bool {
        match self {
            Self::Disabled => false,
            Self::Registered { device, .. } if device.as_str() == device_token => false,
            _ => {
                *self = Self::Exchanging;
                true
            }
        }
    }

    pub(crate) fn issued(&mut self, device: String, expo: String) {
        // The sync worker issues one token at a time. If the request was
        // superseded, the next run will read the device token again.
        if matches!(self, Self::Exchanging) {
            *self = Self::Registered { device, expo };
        }
    }

    pub(crate) fn token(&self) -> Option<&str> {
        match self {
            Self::Registered { expo, .. } => Some(expo),
            _ => None,
        }
    }
}

/// Expo wraps application data in `body`. Local and native deliveries already
/// carry their route; a presentation field must never replace that target.
#[cfg(any(target_os = "android", test))]
pub(crate) fn android_notification_data(mut raw: Map<String, Value>) -> Map<String, Value> {
    if raw.contains_key("serverId") || raw.get("paseoLocal") == Some(&Value::Bool(true)) {
        return raw;
    }
    match raw.get_mut("body") {
        Some(Value::String(body)) => serde_json::from_str(body).unwrap_or(raw),
        Some(Value::Object(data)) => std::mem::take(data),
        _ => raw,
    }
}

/// First four bytes of SHA-256(eventKey), big endian, masked to 31 bits.
pub fn notification_id(event_key: &str) -> i32 {
    let hash = Sha256::digest(event_key.as_bytes());
    let value = (u32::from(hash[0]) << 24)
        | (u32::from(hash[1]) << 16)
        | (u32::from(hash[2]) << 8)
        | u32::from(hash[3]);
    (value & 0x7fff_ffff) as i32
}

/// Original `_updateBadge`: agents requiring attention that are not archived.
/// Each item is an agent row (`{agent: {...}}`) or a bare agent object.
pub fn attention_badge_count<'a>(agents: impl Iterator<Item = &'a Value>) -> u32 {
    agents
        .filter(|row| {
            let agent = match row.get("agent") {
                Some(Value::Object(map)) if !map.is_empty() => row.get("agent").unwrap(),
                _ => row,
            };
            agent.get("requiresAttention") == Some(&Value::Bool(true))
                && agent.get("archivedAt").is_none_or(Value::is_null)
        })
        .count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_registration_rejects_late_tokens_after_refresh_or_permission_loss() {
        let mut registration = PushRegistration::default();
        registration.permission(true);
        assert!(registration.begin_exchange("first"));
        registration.issued("first".into(), "old".into());
        registration.permission(true);
        assert!(!registration.begin_exchange("first"));
        assert_eq!(registration.token(), Some("old"));

        assert!(registration.begin_exchange("second"));
        assert_eq!(registration.token(), None);
        registration.refreshed();
        registration.issued("second".into(), "superseded".into());
        assert_eq!(registration.token(), None);
        assert!(registration.begin_exchange("third"));
        registration.permission(false);
        assert!(!registration.begin_exchange("third"));
        registration.permission(true);
        registration.issued("third".into(), "before-denial".into());
        assert_eq!(registration.token(), None);
        assert!(registration.begin_exchange("third"));
        registration.issued("third".into(), "new".into());
        assert_eq!(registration.token(), Some("new"));
    }

    #[test]
    fn android_notification_data_unwraps_expo_without_redirecting_local_taps() {
        use crate::PlatformRoute;

        let route = |raw: Value| {
            let Value::Object(data) = raw else {
                unreachable!()
            };
            PlatformRoute::from_notification_data(&android_notification_data(data))
        };
        let target = json!({"serverId":"host","agentId":"session"});
        let expected = Some(PlatformRoute::Agent {
            server_id: "host".into(),
            agent_id: "session".into(),
        });
        assert_eq!(route(json!({"body": target.to_string()})), expected);
        assert_eq!(route(json!({"body": target})), expected);
        assert_eq!(route(json!({"body":"not JSON"})), None);
        assert_eq!(
            route(json!({
                "paseoLocal": true,
                "serverId": "host",
                "agentId": "session",
                "body": r#"{"serverId":"another","agentId":"wrong"}"#
            })),
            expected
        );
    }

    #[test]
    fn agent_attention_matches_original_payload() {
        let event = json!({"type":"agent_attention_required","payload":{"shouldNotify":true,"agentId":"a","reason":"permission","timestamp":"t","notification":{"body":"b","data":{"x":1}}}});
        let request = attention_notification(
            "s",
            &event,
            &AttentionView::default(),
            &NotificationLabels::default(),
        )
        .unwrap();
        assert_eq!(request.title, "Approval requested");
        assert_eq!(request.body.as_deref(), Some("b"));
        assert_eq!(request.data["x"], 1);
        assert_eq!(
            request.event_key.as_deref(),
            Some(r#"["s","a","permission","t"]"#)
        );
        let focused = AttentionView {
            visible: true,
            server_id: Some("s".into()),
            kind: Some("agent".into()),
            id: Some("a".into()),
        };
        assert!(
            attention_notification("s", &event, &focused, &NotificationLabels::default()).is_none()
        );
    }

    #[test]
    fn failed_sessions_notify_with_their_error_and_unflagged_events_do_not() {
        let labels = NotificationLabels {
            session_failed: "세션 실패".into(),
            ..NotificationLabels::default()
        };
        let error = json!({"type":"agent_attention_required","payload":{"shouldNotify":true,"agentId":"a","reason":"error","lastError":"boom"}});
        let request =
            attention_notification("s", &error, &AttentionView::default(), &labels).unwrap();
        assert_eq!(request.title, "세션 실패");
        assert_eq!(request.body.as_deref(), Some("boom"));
        let quiet = json!({"type":"terminal_attention_required","payload":{"shouldNotify":false}});
        assert!(attention_notification("s", &quiet, &AttentionView::default(), &labels).is_none());
    }

    #[test]
    fn badge_counts_unarchived_attention() {
        let rows = [
            json!({"agent":{"requiresAttention":true}}),
            json!({"requiresAttention":true,"archivedAt":"x"}),
            json!({"requiresAttention":false}),
        ];
        assert_eq!(attention_badge_count(rows.iter()), 1);
    }
}
