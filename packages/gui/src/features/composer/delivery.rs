//! Port of `lib/features/chat/chat_delivery.dart`: host-scoped delivery that runs regardless
//! of panel visibility. Receipts are followed through an owned `session.events`
//! subscription plus exact-ID queries; client queues drain FIFO into an idle agent.

use super::drafts::*;
use super::i18n::t;
use super::json::*;
use super::service::{ComposerService, PanelNotice, Pending, SendJob, SendOrigin};
use psess_gui_core::CoreError;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub struct HostDelivery {
    /// Draft keys whose drain is in flight.
    pub busy: HashSet<String>,
    /// Idle parents whose managed children are still running in the directory.
    pub waiting_managed: HashSet<String>,
    /// Invalidates an outstanding Send now receipt check when the operator stops.
    pub stops: HashMap<String, u64>,
    /// `key:messageId` exact receipt queries issued on this connection.
    pub queried: HashSet<String>,
    pub receipt_observation: Option<String>,
    pub subscribing: bool,
    /// Draft key → timeline observation id (wakes the drain on turn events).
    pub observations: HashMap<String, String>,
    /// Observation ids that already delivered their snapshot.
    pub observed: HashSet<String>,
    pub generation: u64,
}

pub(crate) fn managed_child_running(
    host: &str,
    agent_id: &str,
    child_host: &str,
    child: &Value,
) -> bool {
    let labels = &child["labels"];
    labels["paseo.parent-agent-id"] == agent_id
        && labels["paseo.parent-server-id"]
            .as_str()
            .unwrap_or(child_host)
            == host
        && child["archivedAt"].is_null()
        && child["snapshotAvailability"] != "last_persisted"
        && (child["turn"]["phase"] == "open"
            || !child["activeTurn"].is_null()
            || (child["turn"]["phase"].is_null() && child["status"] == "running"))
}

pub(crate) fn provider_children_running(children: &[Value]) -> bool {
    children.iter().any(|child| child["status"] == "running")
}

fn ready_head(draft: &Value) -> Option<&Value> {
    let queue = list_ref(&draft["queue"]);
    if non_empty_obj(&draft["pending"])
        || non_empty_obj(&draft["failedMessage"])
        || queue
            .iter()
            .any(|item| matches!(s(&item["state"]), "sending" | "unacknowledged"))
    {
        return None;
    }
    queue.first().filter(|first| first["state"] == "queued")
}

fn idle(agent: &Value) -> bool {
    agent["status"] == "idle"
        && agent["activeTurn"].is_null()
        && agent["preparation"].is_null()
        && agent["snapshotAvailability"] != "last_persisted"
        && !non_empty_list(&agent["pendingPermissions"])
        && !non_empty_list(&agent["queuedMessages"])
        && agent["archivedAt"].is_null()
}

/// Events that can make a held queue drainable (Flutter `_event`).
fn wakes_queue(event: &Value) -> bool {
    let kind = s(get(event, "type"));
    let payload = get(event, "payload");
    kind == "agent_permission_resolved"
        || (kind == "agent.provider_subagents.update"
            && matches!(s(&payload["kind"]), "upsert" | "remove"))
        || (kind == "agent_update"
            && get(payload, "agent").is_object()
            && get(get(payload, "agent"), "preparation").is_null())
        || (kind == "agent_stream"
            && matches!(
                s(get(get(payload, "event"), "type")),
                "turn_completed" | "turn_canceled" | "turn_failed" | "permission_resolved"
            ))
}

/// A transcript update normally belongs only to its replica, except when it
/// also carries a delivery receipt or changes the readiness of a held send.
pub(crate) fn handles_stream(event: &Value) -> bool {
    event["payload"].get("receipt").is_some() || wakes_queue(event) || starts_turn(event)
}

fn starts_turn(event: &Value) -> bool {
    event["type"] == "agent_stream" && event["payload"]["event"]["type"] == "turn_started"
}

impl ComposerService {
    pub(super) fn on_host_event(&mut self, host: &str, event: &Value) {
        if let Some(receipt) = event["payload"].get("receipt")
            && self.supports(host, "agentMessageReceipts")
        {
            self.apply_receipt_everywhere(host, receipt);
        }
        if s(get(event, "type")) == "subscription.restored" {
            let id = s(get(get(event, "payload"), "observationId"));
            if let Some(delivery) = self.delivery.get_mut(host)
                && delivery.receipt_observation.as_deref() == Some(id)
            {
                delivery.queried.clear();
            }
            self.schedule(host);
        }
        self.creation_event(host, event);
        let wake = wakes_queue(event);
        if (wake || starts_turn(event))
            && let Some(delivery) = self.delivery.get(host)
            && !delivery.busy.is_empty()
        {
            // A child started (or settled) after the provider list was
            // requested, or the parent changed turns after our idle read.
            let payload = &event["payload"];
            let agent_id = payload["agentId"]
                .as_str()
                .or_else(|| payload["agent"]["id"].as_str())
                .or_else(|| payload["parentAgentId"].as_str())
                .or_else(|| payload["subagent"]["parentAgentId"].as_str());
            let stale: Vec<_> = delivery
                .busy
                .iter()
                .filter(|key| self.drafts.delivery_agent(key) == agent_id)
                .cloned()
                .collect();
            for key in stale {
                self.invalidate_drain(host, &key);
            }
        }
        if wake {
            self.schedule(host);
        }
    }

    pub(super) fn connection_changed(&mut self, host: &str, closed: bool) {
        let generation = self.hosts.get(host).map(|h| h.generation).unwrap_or(0);
        let delivery = self.delivery.entry(host.to_owned()).or_default();
        if delivery.generation != generation {
            delivery.generation = generation;
            delivery.queried.clear();
        }
        self.creation_connection_changed(host, closed);
        self.schedule(host);
    }

    /// Flutter `_schedule` (the microtask body).
    pub(super) fn schedule(&mut self, host: &str) {
        if !self.connected(host) || !self.drafts.is_loaded() {
            return;
        }
        let Some(core) = self.core.clone() else {
            return;
        };
        let keys = self.drafts.delivery_keys(host, None);
        if let Some(delivery) = self.delivery.get(host) {
            let retired: Vec<_> = delivery
                .observations
                .keys()
                .filter(|key| {
                    self.drafts.peek(key).is_none_or(|draft| {
                        !list_ref(&draft.fields["queue"])
                            .iter()
                            .any(|q| q["state"] == "queued")
                    })
                })
                .cloned()
                .collect();
            for key in retired {
                let delivery = self.delivery.get_mut(host).unwrap();
                if let Some(observation) = delivery.observations.remove(&key) {
                    delivery.observed.remove(&observation);
                    self.pending.remove(&observation);
                    core.cancel_request(&observation);
                    self.invalidate_drain(host, &key);
                }
            }
        }
        if keys.is_empty() {
            return;
        }
        let receipts = self.supports(host, "agentMessageReceipts");
        if receipts {
            let delivery = self.delivery.entry(host.to_owned()).or_default();
            if delivery.receipt_observation.is_none() && !delivery.subscribing {
                delivery.subscribing = true;
                let request = core.observe(
                    host,
                    json!({"type": "session.events.set_subscription.request", "events": ["agent.message_receipt.update"]}),
                    "session.events.set_subscription.response",
                );
                self.pending.insert(
                    request,
                    Pending::ReceiptObservation {
                        host: host.to_owned(),
                    },
                );
            }
        }
        for key in keys {
            let draft = self.drafts.draft(&key).fields.clone();
            if receipts {
                let uncertain = std::iter::once(&draft["pending"]).chain(
                    list_ref(&draft["queue"])
                        .iter()
                        .filter(|item| matches!(s(&item["state"]), "sending" | "unacknowledged")),
                );
                for message in uncertain {
                    let id = s(&message["messageId"]);
                    if id.is_empty() || self.drafts.is_dismissed(&key, id) {
                        continue;
                    }
                    if self
                        .active_sends
                        .get(&key)
                        .is_some_and(|active| active == id)
                    {
                        continue;
                    }
                    let fresh = self
                        .delivery
                        .get_mut(host)
                        .unwrap()
                        .queried
                        .insert(format!("{key}:{id}"));
                    if fresh {
                        self.check_receipt(host, &key, id, false, None);
                    }
                }
            }
            let busy = self
                .delivery
                .get(host)
                .is_some_and(|d| d.busy.contains(&key));
            if !busy
                && !self.active_sends.contains_key(&key)
                && let Some(head) = ready_head(&draft)
            {
                let send_next = head["sendNext"] == true;
                drop(draft);
                if send_next {
                    self.send_head(host, &key);
                } else {
                    self.drain(host, &key);
                }
            }
        }
    }

    /// Exact-ID receipt query (Flutter `ChatDelivery.check`).
    pub fn check_receipt(
        &mut self,
        host: &str,
        key: &str,
        id: &str,
        dismiss: bool,
        panel: Option<u64>,
    ) {
        let Some(core) = self.core.clone() else {
            return;
        };
        if !self.supports(host, "agentMessageReceipts") {
            self.notify(
                panel,
                PanelNotice::CheckFinished {
                    key: key.to_owned(),
                    message_id: id.to_owned(),
                    error: Some(t("composer.errors.deliveryUnsupported")),
                },
            );
            return;
        }
        let identity = key_identity(key);
        let agent = identity.get(2).cloned().unwrap_or_default();
        let operation = if dismiss { "dismiss" } else { "get" };
        let request = core.request(
            host,
            json!({"type": format!("agent.message_receipt.{operation}.request"), "agentId": agent, "messageId": id}),
            &format!("agent.message_receipt.{operation}.response"),
        );
        self.pending.insert(
            request,
            Pending::Receipt {
                host: host.to_owned(),
                key: key.to_owned(),
                id: id.to_owned(),
                dismiss,
                panel,
            },
        );
    }

    pub(super) fn receipt_result(
        &mut self,
        host: &str,
        key: &str,
        id: &str,
        dismiss: bool,
        panel: Option<u64>,
        result: Result<Value, CoreError>,
    ) {
        let agent = key_identity(key).get(2).cloned().unwrap_or_default();
        let request_type = if dismiss {
            "agent.message_receipt.dismiss.request"
        } else {
            "agent.message_receipt.get.request"
        };
        let outcome = match result {
            Ok(payload) => match psess_gui_core::response_error(&payload, request_type) {
                Some(error) => Err(error.message),
                None => {
                    let receipt = get(&payload, "receipt").clone();
                    let valid = s(get(&receipt, "agentId")) == agent
                        && s(get(&receipt, "messageId")) == id
                        && get(&receipt, "revision").is_i64()
                        && (!dismiss || get(&receipt, "dismissed") == &Value::Bool(true));
                    if valid {
                        Ok(receipt)
                    } else {
                        Err("Invalid message receipt identity or dismissal".to_owned())
                    }
                }
            },
            Err(error) => Err(error.message),
        };
        let error = match outcome {
            Ok(receipt) => {
                if dismiss && get(&receipt, "dismissed") == &Value::Bool(true) {
                    self.drafts.dismiss(key, id);
                }
                self.drafts.apply_receipt(key, &receipt);
                if dismiss && !self.drafts.is_dismissed(key, id) {
                    Some(t("composer.errors.dismissalUnconfirmed"))
                } else {
                    None
                }
            }
            // Keep uncertainty durable; reconnect or an explicit Check retries.
            Err(error) => Some(error),
        };
        if dismiss
            && error.is_none()
            && self
                .active_sends
                .get(key)
                .is_some_and(|active| active == id)
        {
            self.active_sends.remove(key);
        }
        if panel.is_some() {
            self.flush_then(super::service::AfterFlush::Nothing { panel: None });
        }
        self.notify(
            panel,
            PanelNotice::CheckFinished {
                key: key.to_owned(),
                message_id: id.to_owned(),
                error,
            },
        );
        let _ = host;
    }

    pub(super) fn receipt_observation_result(
        &mut self,
        host: &str,
        request_id: &str,
        result: Result<Value, CoreError>,
    ) {
        let delivery = self.delivery.entry(host.to_owned()).or_default();
        delivery.subscribing = false;
        match result {
            // Exact-ID recovery still works when event subscription is unavailable.
            Ok(_) => delivery.receipt_observation = Some(request_id.to_owned()),
            Err(_) => delivery.receipt_observation = None,
        }
        self.schedule(host);
    }

    /// Flutter `_drain`: steer the first queued message into an idle agent.
    fn drain(&mut self, host: &str, key: &str) {
        let Some(core) = self.core.clone() else {
            return;
        };
        let delivery = self.delivery.entry(host.to_owned()).or_default();
        if !delivery.busy.insert(key.to_owned()) {
            return;
        }
        let agent = key_identity(key).get(2).cloned().unwrap_or_default();
        match delivery.observations.get(key).cloned() {
            Some(observation) if delivery.observed.contains(&observation) => {
                let request = core.request(
                    host,
                    json!({"type": "fetch_agent_request", "agentId": agent}),
                    "fetch_agent_response",
                );
                self.pending.insert(
                    request,
                    Pending::DrainFetch {
                        host: host.to_owned(),
                        key: key.to_owned(),
                    },
                );
            }
            Some(_) => {
                // The subscription snapshot is still pending; it continues the drain.
            }
            None => {
                let observation = core.observe(
                    host,
                    json!({"type": "agent.timeline.set_subscription.request", "agentIds": [agent]}),
                    "agent.timeline.set_subscription.response",
                );
                delivery
                    .observations
                    .insert(key.to_owned(), observation.clone());
                self.pending.insert(
                    observation,
                    Pending::TimelineObservation {
                        host: host.to_owned(),
                        key: key.to_owned(),
                    },
                );
            }
        }
    }

    pub(super) fn invalidate_drain(&mut self, host: &str, key: &str) {
        if let Some(delivery) = self.delivery.get_mut(host) {
            delivery.busy.remove(key);
            delivery.waiting_managed.remove(key);
        }
        self.pending.retain(|_, request| {
            !matches!(request, Pending::DrainFetch { key: k, .. } | Pending::DrainChildren { key: k, .. } if k == key)
        });
    }

    /// Stop and model recovery both withdraw permission to auto-drain. The
    /// prompts stay editable and can be explicitly sent with Send now.
    pub(super) fn hold_queue(&mut self, host: &str, agent_id: &str) {
        let mut held = false;
        for key in self.drafts.delivery_keys(host, Some(agent_id)) {
            self.invalidate_drain(host, &key);
            let mut queue = self.drafts.draft(&key).fields["queue"].clone();
            let Some(items) = queue.as_array_mut() else {
                continue;
            };
            let mut changed = false;
            for item in items {
                if get(item, "state") == "queued" {
                    hold_message(item);
                    changed = true;
                }
            }
            if !changed {
                continue;
            }
            let mut fields = json!({});
            set(&mut fields, "queue", queue);
            self.drafts.update(&key, fields);
            held = true;
        }
        if held {
            self.after_mutation();
        }
    }

    fn block_queue(&mut self, host: &str, key: &str, error: String) {
        let mut queue = maps(&self.drafts.draft(key).fields["queue"]);
        if let Some(first) = queue.first_mut().filter(|q| q["state"] == "queued") {
            // A failed readiness/observation check sent nothing; preserve queue order.
            set(first, "state", json!("blocked"));
            set(first, "error", json!(error));
        }
        self.drafts.update(key, json!({"queue": queue}));
        if let Some(delivery) = self.delivery.get_mut(host) {
            delivery.busy.remove(key);
        }
    }

    pub(super) fn timeline_observation_result(
        &mut self,
        host: &str,
        key: &str,
        request_id: &str,
        result: Result<Value, CoreError>,
    ) {
        match result {
            Ok(_) => {
                let Some(core) = self.core.clone() else {
                    return;
                };
                let delivery = self.delivery.entry(host.to_owned()).or_default();
                if delivery.observations.get(key).map(String::as_str) != Some(request_id) {
                    core.cancel_request(request_id);
                    delivery.busy.remove(key);
                    return;
                }
                delivery.observed.insert(request_id.to_owned());
                if !delivery.busy.contains(key) {
                    return;
                }
                let agent = key_identity(key).get(2).cloned().unwrap_or_default();
                let request = core.request(
                    host,
                    json!({"type": "fetch_agent_request", "agentId": agent}),
                    "fetch_agent_response",
                );
                self.pending.insert(
                    request,
                    Pending::DrainFetch {
                        host: host.to_owned(),
                        key: key.to_owned(),
                    },
                );
            }
            Err(error) => {
                if let Some(delivery) = self.delivery.get_mut(host) {
                    delivery.observations.remove(key);
                }
                self.block_queue(host, key, error.message);
            }
        }
    }

    pub(super) fn drain_fetch_result(
        &mut self,
        host: &str,
        key: &str,
        result: Result<Value, CoreError>,
    ) {
        let payload = match result {
            Ok(payload) => match psess_gui_core::response_error(&payload, "fetch_agent_request") {
                Some(error) => return self.block_queue(host, key, error.message),
                None => payload,
            },
            Err(error) => return self.block_queue(host, key, error.message),
        };
        let agent = &payload["agent"];
        if !non_empty_obj(agent) {
            return self.block_queue(host, key, t("composer.errors.queuedSessionMissing"));
        }
        if !idle(agent) {
            self.release_drain(host, key);
            return;
        }
        // The parent can have finished its reply before its native children.
        // Check live descriptors even when this conversation isn't mounted.
        if self.supports(host, "providerSubagents")
            && let Some(core) = &self.core
        {
            let agent_id = key_identity(key).get(2).cloned().unwrap_or_default();
            let request = core.request(
                host,
                json!({"type":"agent.provider_subagents.list.request", "parentAgentId":agent_id}),
                "agent.provider_subagents.list.response",
            );
            self.pending.insert(
                request,
                Pending::DrainChildren {
                    host: host.to_owned(),
                    key: key.to_owned(),
                },
            );
            return;
        }
        self.send_head(host, key);
    }

    pub(super) fn drain_children_result(
        &mut self,
        host: &str,
        key: &str,
        result: Result<Value, CoreError>,
    ) {
        let payload = match result {
            Ok(payload) => payload,
            Err(error) => return self.block_queue(host, key, error.message),
        };
        if let Some(error) =
            psess_gui_core::response_error(&payload, "agent.provider_subagents.list.request")
        {
            return self.block_queue(host, key, error.message);
        }
        if provider_children_running(list_ref(&payload["subagents"])) {
            self.release_drain(host, key);
            return;
        }
        self.send_head(host, key);
    }

    fn release_drain(&mut self, host: &str, key: &str) {
        if let Some(delivery) = self.delivery.get_mut(host) {
            delivery.busy.remove(key);
        }
    }

    fn managed_busy(&self, host: &str, agent_id: &str) -> bool {
        self.last_state.as_ref().is_some_and(|state| {
            list_ref(&state["hosts"]).iter().any(|row| {
                row["status"] == "connected"
                    && state.directory(row).is_some_and(|directory| {
                        directory.agents.iter().any(|child| {
                            managed_child_running(
                                host,
                                agent_id,
                                s(&row["serverId"]),
                                crate::common::json::agent_of(child),
                            )
                        })
                    })
            })
        })
    }

    pub(super) fn wake_managed_waiters(&mut self) {
        let mut ready = Vec::new();
        for (host, delivery) in &self.delivery {
            for key in &delivery.waiting_managed {
                let identity = key_identity(key);
                if !self.managed_busy(host, &identity[2]) {
                    ready.push((host.clone(), key.clone()));
                }
            }
        }
        for (host, key) in ready {
            if let Some(delivery) = self.delivery.get_mut(&host) {
                delivery.waiting_managed.remove(&key);
            }
            self.schedule(&host);
        }
    }

    fn send_head(&mut self, host: &str, key: &str) {
        let draft = self.drafts.draft(key).fields.clone();
        let Some(head) = ready_head(&draft) else {
            return self.release_drain(host, key);
        };
        let agent_id = key_identity(key).get(2).cloned().unwrap_or_default();
        if self.active_sends.contains_key(key) || self.stopping(host, &agent_id) {
            return self.release_drain(host, key);
        }
        if head["sendNext"] != true && self.managed_busy(host, &agent_id) {
            let delivery = self.delivery.entry(host.to_owned()).or_default();
            delivery.waiting_managed.insert(key.to_owned());
            delivery.busy.remove(key);
            return;
        }
        let behavior = if head["sendNext"] == true {
            s(&head["activeTurnBehavior"])
        } else {
            "steer"
        };
        let mut queue = maps(&draft["queue"]);
        let sending = queued_message_for_delivery(head, behavior);
        queue[0] = merged(&sending, &json!({"state": "sending"}));
        drop(draft);
        self.drafts.update(key, json!({"queue": queue}));
        self.start_send(SendJob {
            host: host.to_owned(),
            key: key.to_owned(),
            agent_id,
            message: sending,
            origin: SendOrigin::Queue { drain: true },
            panel: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interjection_child_wait_is_host_scoped_and_not_idle() {
        let mut child = json!({"status":"running","labels":{"paseo.parent-agent-id":"parent"}});
        assert!(managed_child_running("host", "parent", "host", &child));
        assert!(!managed_child_running(
            "host",
            "parent",
            "elsewhere",
            &child
        ));
        child["labels"]["paseo.parent-server-id"] = json!("host");
        assert!(managed_child_running("host", "parent", "elsewhere", &child));
        assert!(!managed_child_running("host", "other", "elsewhere", &child));
        child["turn"] = json!({"phase":"closed"});
        assert!(!managed_child_running(
            "host",
            "parent",
            "elsewhere",
            &child
        ));
        child["turn"] = json!({"phase":"open"});
        child["archivedAt"] = json!("2026-01-01T01:00:00Z");
        assert!(!managed_child_running(
            "host",
            "parent",
            "elsewhere",
            &child
        ));
        assert!(!idle(
            &json!({"status":"idle","activeTurn":{"waitingFor":"background_work"}})
        ));
        assert!(!idle(
            &json!({"status":"idle","queuedMessages":[{"clientMessageId":"steer"}]})
        ));
        assert!(idle(&json!({"status":"idle","activeTurn":null})));
        assert!(provider_children_running(&[json!({"status":"running"})]));
        assert!(!provider_children_running(&[json!({"status":"completed"})]));
    }
}
