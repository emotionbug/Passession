//! Port of `lib/features/chat/chat_drafts.dart`: durable client-owned drafts and queues. A
//! queue is never a daemon API. Draft JSON objects keep every field they were loaded with.
//!
//! Ownership rules that protect newer input (latest main):
//! - a late acknowledgement clears the composer only when its `editorGeneration` still equals
//!   the submitted snapshot's generation; identical retyping is a new edit;
//! - a late failure records `sendError`/`failedMessage` beside the editor and never writes the
//!   failed content over it;
//! - receipts apply monotonically by revision per message id; a dismissal is sticky.

use super::attachments::wire_attachment;
use super::blobs::{ImageContent, ImageIdentity};
use super::json::*;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

pub const DRAFTS_STORAGE_KEY: &str = "paseo.chat.drafts.v1";
/// A send that was in flight when the drafts were last saved (`sending` on load).
fn unconfirmed() -> String {
    super::i18n::t("composer.errors.deliveryUnconfirmed")
}

/// `ChatDrafts.key`: `jsonEncode([serverId, workspaceId, id])`.
pub fn draft_key(server_id: &str, workspace_id: &str, id: &str) -> String {
    serde_json::to_string(&[server_id, workspace_id, id]).unwrap_or_default()
}

/// `ChatDrafts.workspaceKey`.
pub fn workspace_key(server_id: &str, workspace_id: &str) -> String {
    serde_json::to_string(&[server_id, workspace_id]).unwrap_or_default()
}

/// The decoded `[serverId, workspaceId, id]` identity of a draft key.
pub fn key_identity(key: &str) -> Vec<String> {
    serde_json::from_str::<Value>(key)
        .ok()
        .map(|value| list_ref(&value).iter().map(display).collect())
        .unwrap_or_default()
}

fn default_draft() -> Value {
    json!({"text": "", "attachments": [], "images": [], "queue": [], "config": {}})
}

fn tracks_message(draft: &Value, id: &str) -> bool {
    draft["pending"]["messageId"] == id
        || draft["failedMessage"]["messageId"] == id
        || list_ref(&draft["queue"])
            .iter()
            .any(|item| item["messageId"] == id)
}

// Delivery evidence is needed only while a local draft could act on it.
// The daemon, not the editor, owns the session's receipt history.
fn prune_receipts(draft: &mut Value) {
    let Some(receipts) = draft.get_mut("receipts") else {
        return;
    };
    let mut receipts = receipts.take();
    if let Some(records) = receipts.as_object_mut() {
        records.retain(|id, _| tracks_message(draft, id));
        if !records.is_empty() {
            draft["receipts"] = receipts;
            return;
        }
    }
    remove(draft, "receipts");
}

/// receipt is accepted, or submitted with acknowledgement no longer pending.
pub fn receipt_resolved(receipt: &Value) -> bool {
    let phase = s(get(receipt, "phase"));
    phase == "accepted"
        || (phase == "submitted"
            && get(get(receipt, "correlation"), "acknowledgementPending") == &Value::Bool(false))
}

pub fn receipt_can_retry(receipt: &Value) -> bool {
    s(get(receipt, "phase")) == "not_delivered"
        && get(receipt, "canRetry") == &Value::Bool(true)
        && get(receipt, "dismissed") != &Value::Bool(true)
}

/// A second Enter while an interjection is still being admitted must wait for that
/// exact send, not for the parent to go idle. Future prompts keep their FIFO order.
pub(super) fn enqueue(draft: &Value, message: Value, interject: bool) -> Vec<Value> {
    let mut queue = maps(get(draft, "queue"));
    let mut item = message;
    item["state"] = json!("queued");
    item["createdAt"] = json!(super::ops::now_rfc3339());
    if interject {
        item["sendNext"] = json!(true);
        let index = queue
            .iter()
            .position(|q| {
                q["sendNext"] != true && !matches!(s(&q["state"]), "sending" | "unacknowledged")
            })
            .unwrap_or(queue.len());
        queue.insert(index, item);
    } else {
        queue.push(item);
    }
    queue
}

pub(super) fn hold_message(message: &mut Value) {
    remove(message, "sendNext");
    message["state"] = json!("blocked");
    message["error"] = json!(super::i18n::t("composer.delivery.modelRecoveryHeld"));
}

/// The behavior is part of the daemon's durable request fingerprint. Once an attempt has
/// begun, even an omitted behavior must be replayed unchanged.
pub fn queued_message_for_delivery(message: &Value, active_turn_behavior: &str) -> Value {
    let attempted = get(message, "deliveryAttempted") == &Value::Bool(true)
        || matches!(
            s(get(message, "state")),
            "sending" | "unacknowledged" | "rejected"
        );
    let mut out = obj(message);
    out.remove("sendNext");
    if !attempted {
        out.insert("activeTurnBehavior".into(), json!(active_turn_behavior));
    }
    out.insert("deliveryAttempted".into(), json!(true));
    Value::Object(out)
}

/// Wire fields of `send_agent_message_request` without images. Images go through
/// `ops::wire_images` (retained blobs are read and encoded off the GUI thread).
pub fn agent_message_fields(agent_id: &str, message: &Value) -> Value {
    let mut out = Map::new();
    out.insert("agentId".into(), json!(agent_id));
    out.insert("text".into(), get(message, "text").clone());
    out.insert("messageId".into(), get(message, "messageId").clone());
    if let Some(behavior) = message.get("activeTurnBehavior").filter(|v| !v.is_null()) {
        out.insert("activeTurnBehavior".into(), behavior.clone());
    }
    out.insert(
        "attachments".into(),
        Value::Array(
            list_ref(get(message, "attachments"))
                .iter()
                .filter(|item| item.is_object())
                .map(wire_attachment)
                .collect(),
        ),
    );
    Value::Object(out)
}

#[derive(Default)]
pub struct DraftStore {
    drafts: HashMap<String, Rc<Value>>,
    /// Identities for the top-level image objects, in the order shown in the attachment tray.
    image_ids: HashMap<String, Vec<Option<Rc<ImageIdentity>>>>,
    inbox: BTreeMap<String, Vec<Value>>,
    intents: Vec<String>,
    dirty_drafts: HashSet<String>,
    loaded: bool,
    /// Bumped on every change; the persisted revision trails it.
    revision: u64,
    saved_revision: u64,
    /// Bumped whenever some draft's pending/queue changes (timeline outgoing rows).
    outgoing_revision: u64,
    pub persistence_error: Option<String>,
    /// Editor or attachment inbox changes since the last drain.
    changed: bool,
    /// Only drafts with work that a daemon event could settle: key -> (host, agent).
    delivery_targets: HashMap<String, (String, String)>,
    delivery_changed: HashSet<String>,
}

impl DraftStore {
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    pub fn outgoing_revision(&self) -> u64 {
        self.outgoing_revision
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    // Decode identities at the mutation boundary, not on every host wake or receipt.
    fn refresh_delivery(&mut self, key: &str) {
        let Ok([host, _, agent]) = <[String; 3]>::try_from(key_identity(key)) else {
            return;
        };
        if agent == "draft" {
            return;
        }
        if self.peek(key).is_some_and(|draft| {
            draft["draft"] != true
                && (non_empty_obj(&draft["pending"])
                    || non_empty_obj(&draft["failedMessage"])
                    || non_empty_list(&draft["queue"]))
        }) {
            self.delivery_targets
                .insert(key.to_owned(), (host.clone(), agent));
        } else {
            self.delivery_targets.remove(key);
        }
        // The last removal must still wake delivery to release its observation.
        self.delivery_changed.insert(host);
    }

    pub(super) fn delivery_keys(&self, host: &str, agent: Option<&str>) -> Vec<String> {
        self.delivery_targets
            .iter()
            .filter(|(_, (server, id))| server == host && agent.is_none_or(|agent| id == agent))
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub(super) fn delivery_agent(&self, key: &str) -> Option<&str> {
        self.delivery_targets.get(key).map(|(_, id)| id.as_str())
    }

    /// Load the persisted payload (`{drafts, inbox, intents}`, object or JSON string). Editor
    /// edits made before stored drafts load take precedence over them.
    pub fn load(&mut self, saved: &Value) {
        if self.loaded {
            return;
        }
        let parsed;
        let saved = match saved {
            Value::String(text) => match serde_json::from_str::<Value>(text) {
                Ok(value) => {
                    parsed = value;
                    &parsed
                }
                Err(error) => {
                    self.persistence_error = Some(error.to_string());
                    return;
                }
            },
            other => other,
        };
        let invalid_root = !saved.is_null() && !saved.is_object();
        let invalid_drafts = saved.get("drafts").is_some_and(|value| !value.is_object());
        if invalid_root || invalid_drafts {
            self.persistence_error =
                Some("Saved composer drafts have an invalid structure.".into());
            return;
        }
        // Only a decoded snapshot can authorize saves and image garbage collection.
        self.loaded = true;
        if let Some(drafts) = get(saved, "drafts").as_object() {
            for (key, value) in drafts {
                if self.dirty_drafts.contains(key) {
                    continue;
                }
                let mut value = Value::Object(obj(value));
                if let Some(queue) = value["queue"].as_array_mut() {
                    for queued in queue {
                        if !queued.is_object() {
                            *queued = json!({});
                        }
                        if queued["state"] == "sending" {
                            queued["state"] = json!("unacknowledged");
                            queued["error"] = json!(unconfirmed());
                        } else if queued["sendNext"] == true {
                            // A restarted client cannot assume this is still the same run.
                            hold_message(queued);
                        }
                    }
                } else {
                    value["queue"] = json!([]);
                }
                prune_receipts(&mut value);
                self.replace_image_ids(key, get(&value, "images"));
                self.drafts.insert(key.clone(), Rc::new(value));
                self.changed = true;
                self.refresh_delivery(key);
            }
        }
        self.dirty_drafts = HashSet::new();
        if let Some(inbox) = get(saved, "inbox").as_object() {
            for (key, items) in inbox {
                let current = self.inbox.entry(key.clone()).or_default();
                for item in list_ref(items) {
                    let item = Value::Object(obj(item));
                    if !current.contains(&item) {
                        current.push(item);
                    }
                }
                self.changed = true;
            }
        }
        for intent in list_ref(get(saved, "intents")) {
            if let Some(intent) = intent.as_str()
                && !self.intents.iter().any(|i| i == intent)
            {
                self.intents.push(intent.to_owned());
            }
        }
        self.outgoing_revision += 1;
    }

    /// `draft(key)`: the draft, created with defaults when absent.
    pub fn draft(&mut self, key: &str) -> &Value {
        self.draft_entry(key)
    }

    pub fn draft_snapshot(&mut self, key: &str) -> Rc<Value> {
        if let Some(draft) = self.drafts.get(key) {
            return draft.clone();
        }
        self.draft_entry(key).clone()
    }

    fn draft_entry(&mut self, key: &str) -> &mut Rc<Value> {
        self.drafts
            .entry(key.to_owned())
            .or_insert_with(|| Rc::new(default_draft()))
    }

    fn draft_mut(&mut self, key: &str) -> &mut Value {
        Rc::make_mut(self.draft_entry(key))
    }

    /// Read-only view; None when the draft was never touched.
    pub fn peek(&self, key: &str) -> Option<&Value> {
        self.drafts.get(key).map(Rc::as_ref)
    }

    pub fn field(&mut self, key: &str, field: &str) -> Value {
        get(self.draft(key), field).clone()
    }

    pub fn image_identity(&self, key: &str, index: usize) -> Option<&Rc<ImageIdentity>> {
        self.image_ids.get(key)?.get(index)?.as_ref()
    }

    fn replace_image_ids(&mut self, key: &str, images: &Value) {
        let previous = self.image_ids.get(key).into_iter().flatten();
        let current = self
            .peek(key)
            .map_or(&Value::Null, |draft| get(draft, "images"));
        let previous = list_ref(current)
            .iter()
            .filter(|image| image.is_object())
            .zip(previous)
            .filter_map(|(image, id)| Some((ImageContent::from_value(image)?, id.as_ref()?)));
        let next: Vec<_> = list_ref(images)
            .iter()
            .filter(|image| image.is_object())
            .map(|image| {
                let content = ImageContent::from_value(image)?;
                // Compare payloads only on image-list mutations; removing an earlier image does
                // not force the remaining inline content through SHA-256 again.
                let retained = previous
                    .clone()
                    .find_map(|(old, id)| (old == content).then(|| Rc::clone(id)));
                Some(retained.unwrap_or_else(|| Rc::new(content.identity())))
            })
            .collect();
        if next.is_empty() {
            self.image_ids.remove(key);
        } else {
            self.image_ids.insert(key.to_owned(), next);
        }
    }

    pub fn update(&mut self, key: &str, fields: Value) {
        if !self.loaded {
            self.dirty_drafts.insert(key.to_owned());
        }
        let editor = ["text", "attachments", "images"]
            .iter()
            .any(|f| fields.get(*f).is_some());
        let delivery = [
            "queue",
            "pending",
            "failedMessage",
            "receipts",
            "dismissedMessageIds",
        ]
        .iter()
        .any(|f| fields.get(*f).is_some())
            || (fields.get("draft").is_some()
                && self
                    .peek(key)
                    .is_some_and(|draft| draft["draft"] != fields["draft"]));
        if let Some(images) = fields.get("images") {
            self.replace_image_ids(key, images);
        }
        let current = self.draft_mut(key);
        if editor {
            let generation = get(current, "editorGeneration").as_i64().unwrap_or(0) + 1;
            set(current, "editorGeneration", json!(generation));
        }
        if let (Some(target), Value::Object(source)) = (current.as_object_mut(), fields) {
            target.extend(source);
        }
        if delivery {
            prune_receipts(current);
        }
        self.save(Some(key), delivery);
    }

    /// A completed edit can replace only its own slot. Keep concurrent text and imports.
    pub(super) fn replace_preview_image(
        &mut self,
        key: &str,
        index: usize,
        expected: &Value,
        replacement: Value,
    ) -> bool {
        let Some(images) = self.peek(key).and_then(|d| d["images"].as_array()) else {
            return false;
        };
        if images.get(index) != Some(expected) {
            return false;
        }
        let mut updated = Vec::with_capacity(images.len());
        updated.extend_from_slice(&images[..index]);
        updated.push(replacement);
        updated.extend_from_slice(&images[index + 1..]);
        let mut fields = Map::new();
        fields.insert("images".into(), Value::Array(updated));
        self.update(key, Value::Object(fields));
        true
    }

    /// A mixed share is one editor change, never a queue mutation.
    pub(super) fn append_shared(
        &mut self,
        key: &str,
        text: &str,
        images: Vec<Value>,
        attachments: Vec<Value>,
    ) {
        let draft = self.draft_mut(key);
        let mut fields = Map::new();
        if !text.is_empty() {
            let combined = super::extension_draft_text(s(&draft["text"]), text);
            fields.insert("text".into(), Value::String(combined));
        }
        for (field, items) in [("images", images), ("attachments", attachments)] {
            if items.is_empty() {
                continue;
            }
            let mut current = match draft[field].take() {
                Value::Array(current) => current,
                _ => Vec::new(),
            };
            current.extend(items);
            fields.insert(field.into(), Value::Array(current));
        }
        self.update(key, Value::Object(fields));
    }

    pub fn add_attachments(
        &mut self,
        server_id: &str,
        workspace_id: &str,
        attachments: Vec<Value>,
        intent_id: Option<&str>,
    ) {
        if let Some(intent) = intent_id {
            if self.intents.iter().any(|i| i == intent) {
                return;
            }
            self.intents.push(intent.to_owned());
        }
        let key = workspace_key(server_id, workspace_id);
        let inbox = self.inbox.entry(key).or_default();
        for attachment in attachments {
            if !inbox.contains(&attachment) {
                inbox.push(attachment);
            }
        }
        self.changed = true;
        self.save(None, false);
    }

    pub fn add_draft_attachments(
        &mut self,
        key: &str,
        attachments: Vec<Value>,
        intent_id: Option<&str>,
    ) {
        if let Some(intent) = intent_id {
            if self.intents.iter().any(|i| i == intent) {
                return;
            }
            self.intents.push(intent.to_owned());
        }
        let mut current = maps(get(self.draft(key), "attachments"));
        for attachment in attachments {
            if !current.contains(&attachment) {
                current.push(attachment);
            }
        }
        self.update(key, json!({"attachments": current}));
    }

    pub fn take_attachments(&mut self, server_id: &str, workspace_id: &str, draft_key: &str) {
        let Some(pending) = self.inbox.remove(&workspace_key(server_id, workspace_id)) else {
            return;
        };
        if pending.is_empty() {
            return;
        }
        let mut current = maps(get(self.draft(draft_key), "attachments"));
        for attachment in pending {
            if !current.contains(&attachment) {
                current.push(attachment);
            }
        }
        self.update(draft_key, json!({"attachments": current}));
    }

    pub fn inbox_pending(&self, server_id: &str, workspace_id: &str) -> bool {
        self.inbox
            .get(&workspace_key(server_id, workspace_id))
            .is_some_and(|items| !items.is_empty())
    }

    pub fn owns_pending(&mut self, key: &str, submitted: &Value) -> bool {
        let id = owned(get(submitted, "messageId"));
        get(get(self.draft(key), "pending"), "messageId") == get(submitted, "messageId")
            && !self.is_dismissed(key, &id)
    }

    pub fn is_dismissed(&self, key: &str, id: &str) -> bool {
        self.drafts.get(key).is_some_and(|draft| {
            list_ref(get(draft, "dismissedMessageIds"))
                .iter()
                .any(|v| v.as_str() == Some(id))
        })
    }

    pub fn acknowledge(&mut self, key: &str, submitted: &Value) {
        let id = owned(get(submitted, "messageId"));
        if self.is_dismissed(key, &id) {
            return;
        }
        let current = self.draft_mut(key);
        let pending = get(current, "pending");
        let acknowledged = s(get(pending, "messageId")) == id;
        if non_empty_obj(pending) && !acknowledged {
            return;
        }
        // Equality of content is not ownership: identical retyping is a new edit.
        let submitted_generation = get(submitted, "editorGeneration");
        let clears_editor = !submitted_generation.is_null()
            && get(current, "editorGeneration") == submitted_generation;
        if clears_editor {
            let generation = get(current, "editorGeneration").as_i64().unwrap_or(0) + 1;
            set(current, "text", json!(""));
            set(current, "attachments", json!([]));
            set(current, "images", json!([]));
            set(current, "editorGeneration", json!(generation));
        }
        if acknowledged && !id.is_empty() {
            remove(current, "pending");
        }
        if s(get(current, "sendErrorMessageId")) == id && !id.is_empty() {
            remove(current, "sendError");
            remove(current, "sendErrorMessageId");
        }
        if clears_editor {
            self.image_ids.remove(key);
        }
        self.save(Some(key), true);
    }

    /// The fork tab is disposable only after its request succeeded and no
    /// newer edits, shared files or pending deliveries depend on it.
    pub(super) fn discard_empty_fork(&mut self, key: &str) -> bool {
        let draft = self.draft(key);
        if !s(&draft["text"]).is_empty()
            || non_empty_list(&draft["attachments"])
            || non_empty_list(&draft["images"])
            || non_empty_list(&draft["queue"])
            || non_empty_obj(&draft["pending"])
            || non_empty_obj(&draft["failedMessage"])
        {
            return false;
        }
        self.drafts.remove(key);
        self.image_ids.remove(key);
        self.save(Some(key), true);
        true
    }

    /// A local tombstone also guards legacy hosts, but never claims remote cancel.
    pub fn dismiss(&mut self, key: &str, id: &str) {
        let current = self.draft_mut(key);
        let mut dismissed: Vec<Value> = list_ref(get(current, "dismissedMessageIds"))
            .iter()
            .filter(|v| v.is_string())
            .cloned()
            .collect();
        if !dismissed.iter().any(|v| v.as_str() == Some(id)) {
            dismissed.push(json!(id));
        }
        set(current, "dismissedMessageIds", Value::Array(dismissed));
        if current["pending"]["messageId"] == id {
            remove(current, "pending");
        }
        if current["failedMessage"]["messageId"] == id {
            remove(current, "failedMessage");
        }
        if let Some(queue) = current.get_mut("queue").and_then(Value::as_array_mut) {
            queue.retain(|item| item["messageId"] != id);
        }
        if let Some(receipts) = current.get_mut("receipts") {
            remove(receipts, id);
        }
        if s(get(current, "sendErrorMessageId")) == id {
            remove(current, "sendError");
            remove(current, "sendErrorMessageId");
        }
        self.save(Some(key), true);
    }

    /// Monotonic exact-ID delivery evidence. A canonical user row is not a receipt.
    pub fn apply_receipt(&mut self, key: &str, receipt: &Value) -> bool {
        let id = s(&receipt["messageId"]);
        let (Some(current), Some(revision)) = (self.peek(key), receipt["revision"].as_i64()) else {
            return false;
        };
        if id.is_empty()
            || !tracks_message(current, id)
            || key_identity(key).get(2).map(String::as_str) != receipt["agentId"].as_str()
        {
            return false;
        }
        let previous = &current["receipts"][id];
        if previous["revision"].as_i64().unwrap_or(-1) >= revision {
            return false;
        }
        if receipt["dismissed"] == true
            || previous["dismissed"] == true
            || self.is_dismissed(key, id)
        {
            self.dismiss(key, id);
            return true;
        }
        if receipt_resolved(receipt) {
            if current["pending"]["messageId"] == id {
                let pending = current["pending"].clone();
                self.acknowledge(key, &pending);
            }
            let current = self.draft_mut(key);
            if current["failedMessage"]["messageId"] == id {
                remove(current, "failedMessage");
                if current["sendErrorMessageId"] == id {
                    remove(current, "sendError");
                    remove(current, "sendErrorMessageId");
                }
            }
            if let Some(queue) = current.get_mut("queue").and_then(Value::as_array_mut) {
                queue.retain(|item| item["messageId"] != id);
            }
            if let Some(receipts) = current.get_mut("receipts") {
                remove(receipts, id);
            }
        } else {
            let current = self.draft_mut(key);
            current["receipts"][id] = receipt.clone();
            if matches!(s(&receipt["phase"]), "rejected" | "not_delivered") {
                if current["pending"]["messageId"] == id {
                    current["failedMessage"] = current["pending"].take();
                    remove(current, "pending");
                    current["sendError"] = receipt["error"].clone();
                    current["sendErrorMessageId"] = json!(id);
                }
                if let Some(queue) = current.get_mut("queue").and_then(Value::as_array_mut)
                    && let Some(item) = queue.iter_mut().find(|item| item["messageId"] == id)
                {
                    item["state"] = json!("rejected");
                    item["error"] = receipt["error"].clone();
                }
            }
        }
        self.save(Some(key), true);
        true
    }

    /// Record a failed send of `submitted` beside the editor; never overwrites newer editor
    /// content. `rejected` (definite) moves the message to `failedMessage`.
    pub fn fail_send(&mut self, key: &str, submitted: &Value, error: &str, rejected: bool) -> bool {
        if !self.owns_pending(key, submitted) {
            return false;
        }
        let id = owned(get(submitted, "messageId"));
        let current = self.draft_mut(key);
        let receipt = get(get(current, "receipts"), &id).clone();
        if receipt_resolved(&receipt) || get(&receipt, "dismissed") == &Value::Bool(true) {
            return false;
        }
        set(current, "sendError", json!(error));
        set(current, "sendErrorMessageId", json!(id));
        if rejected && !non_empty_obj(&receipt) {
            set(current, "failedMessage", submitted.clone());
            remove(current, "pending");
        }
        self.save(Some(key), true);
        true
    }

    /// The message a submit sends: the composer text trimmed and the attachments.
    pub fn snapshot(&mut self, key: &str) -> Value {
        let draft = self.draft(key);
        json!({
            "messageId": uuid::Uuid::new_v4().to_string(),
            "editorGeneration": get(draft, "editorGeneration").as_i64().unwrap_or(0),
            "text": s(get(draft, "text")).trim(),
            "attachments": list_ref(get(draft, "attachments")),
            "images": list_ref(get(draft, "images")),
        })
    }

    /// Commit only against the snapshot shown by the editor. Returns whether the queue entry
    /// itself was edited; otherwise the edited content lands in the composer for review.
    pub fn edit_queued_message(&mut self, key: &str, original: &Value, text: &str) -> bool {
        let current = self.draft(key).clone();
        let mut queue = maps(get(&current, "queue"));
        let index = queue
            .iter()
            .position(|item| get(item, "messageId") == get(original, "messageId"));
        if let Some(index) = index {
            let state = s(get(&queue[index], "state"));
            if matches!(state, "queued" | "blocked" | "rejected") && same(&queue[index], original) {
                let mut edited = obj(&queue[index]);
                edited.insert("text".into(), json!(text));
                edited.insert("state".into(), json!("queued"));
                edited.insert("error".into(), Value::Null);
                if s(get(original, "state")) == "rejected" {
                    // An explicit edit of a definitely rejected request is a new message.
                    edited.insert("messageId".into(), json!(uuid::Uuid::new_v4().to_string()));
                    edited.remove("deliveryAttempted");
                    edited.remove("activeTurnBehavior");
                }
                queue[index] = Value::Object(edited);
                self.update(key, json!({"queue": queue}));
                return true;
            }
        }
        let mut parts = Vec::new();
        let existing = s(get(&current, "text"));
        if !existing.is_empty() {
            parts.push(existing.to_owned());
        }
        if !text.is_empty() {
            parts.push(text.to_owned());
        }
        let mut fields = Map::new();
        fields.insert("text".into(), json!(parts.join("\n\n")));
        for field in ["attachments", "images"] {
            let mut values = list(get(&current, field));
            for value in list_ref(get(original, field)) {
                if !values.contains(value) {
                    values.push(value.clone());
                }
            }
            fields.insert(field.into(), Value::Array(values));
        }
        self.update(key, Value::Object(fields));
        false
    }

    fn save(&mut self, key: Option<&str>, delivery: bool) {
        self.revision += 1;
        if let Some(key) = key {
            self.changed = true;
            if delivery {
                self.outgoing_revision += 1;
                self.refresh_delivery(key);
            }
        }
    }

    /// The payload to persist when unsaved changes exist (`{drafts, inbox, intents}`).
    pub fn take_save(&mut self) -> Option<Value> {
        if !self.loaded || self.saved_revision == self.revision {
            return None;
        }
        self.saved_revision = self.revision;
        let drafts: Map<String, Value> = self
            .drafts
            .iter()
            .map(|(k, v)| (k.clone(), v.as_ref().clone()))
            .collect();
        let mut payload = json!({"inbox":self.inbox, "intents":self.intents});
        payload["drafts"] = Value::Object(drafts);
        Some(payload)
    }

    /// Force the next `take_save` to produce a payload (a flush needs its own durable write).
    pub fn mark_dirty(&mut self) {
        self.revision += 1;
    }

    /// Whether every change up to now has been handed to persistence.
    pub fn flushed(&self) -> bool {
        self.saved_revision == self.revision
    }

    pub fn drain_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    pub fn drain_delivery_changed(&mut self) -> HashSet<String> {
        std::mem::take(&mut self.delivery_changed)
    }

    /// Every retained image blob referenced by any draft, pending, queued or failed message.
    pub fn referenced_blobs(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        let mut collect = |images: &Value| {
            for image in list_ref(images) {
                for source in [image, get(image, "markupOriginal")] {
                    if let Some(id) = source.get("blobId").and_then(Value::as_str) {
                        out.insert(id.to_owned());
                    }
                }
            }
        };
        for draft in self.drafts.values() {
            collect(get(draft, "images"));
            collect(get(get(draft, "pending"), "images"));
            collect(get(get(draft, "failedMessage"), "images"));
            for item in list_ref(get(draft, "queue")) {
                collect(get(item, "images"));
            }
        }
        out
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;

    #[test]
    fn inbound_files_append_only_to_the_chosen_host_and_session_draft() {
        let mut store = DraftStore::default();
        let chosen = draft_key("host-b", "directory", "session");
        let other = draft_key("host-a", "directory", "session");
        let previous = json!({"blobId": "old", "mimeType": "image/png"});
        let incoming = json!({"blobId": "new", "mimeType": "image/jpeg"});
        store.load(&json!({}));
        store.update(&other, json!({"text": "other host"}));
        store.update(
            &chosen,
            json!({
                "text": "unsent draft",
                "images": [previous.clone()],
                "attachments": [{"id": "file"}],
                "queue": [{"messageId": "existing"}]
            }),
        );

        store.append_shared(&chosen, "", vec![incoming.clone()], Vec::new());

        let draft = store.draft(&chosen);
        assert_eq!(draft["text"], "unsent draft");
        assert_eq!(draft["images"], json!([previous, incoming]));
        assert_eq!(draft["attachments"], json!([{"id": "file"}]));
        assert_eq!(draft["queue"], json!([{"messageId": "existing"}]));
        assert!(draft.get("pending").is_none());
        assert_eq!(store.draft(&other)["images"], json!([]));
    }

    #[test]
    fn corrupt_drafts_never_authorize_image_collection_or_replacement() {
        for saved in [json!("{partial"), json!("42"), json!({"drafts":[]})] {
            let mut store = DraftStore::default();
            store.load(&saved);
            assert!(store.persistence_error.is_some());
            assert!(!store.is_loaded());
            store.update("key", json!({"text":"unsaved edit"}));
            store.mark_dirty();
            assert!(store.take_save().is_none());
        }
    }

    #[test]
    fn markup_never_replaces_a_changed_slot_or_tramples_another_import() {
        let mut store = DraftStore::default();
        let original = json!({"blobId": "original"});
        let edited = json!({"blobId": "edited", "markupOriginal": original});
        let other = json!({"blobId": "other"});
        store.load(&json!({"drafts":{"key":{"images":[original]}}}));
        store.update("key", json!({"text":"typing", "images":[original, other]}));
        assert!(store.replace_preview_image("key", 0, &original, edited.clone()));
        assert!(!store.replace_preview_image("key", 0, &original, other.clone()));
        assert!(!store.replace_preview_image("key", 2, &original, other.clone()));
        assert_eq!(store.draft("key")["text"], "typing");
        assert_eq!(store.draft("key")["images"], json!([edited, other]));
        assert!(store.referenced_blobs().contains("original"));
        assert!(store.replace_preview_image("key", 0, &edited, original.clone()));
        assert_eq!(store.draft("key")["images"], json!([original, other]));
        assert!(!store.referenced_blobs().contains("edited"));
    }

    #[test]
    fn delivery_tracks_only_unsettled_agent_drafts_across_load_and_dismissal() {
        let mut store = DraftStore::default();
        let key = draft_key("host", "one", "agent");
        let failed = draft_key("host", "two", "agent");
        let new = draft_key("host", "one", "new-tab");
        let message = json!({"messageId":"one"});
        store.update(&key, json!({"pending":message}));
        store.load(&json!({"drafts":{
            (&key):{"text":"stale"},
            (&failed):{"failedMessage":message},
            (&new):{"draft":true,"pending":message},
            (draft_key("host","one","draft")):{"pending":message},
            (draft_key("host","one","other")):{"text":"typing"},
            (draft_key("elsewhere","one","agent")):{"pending":message}
        }}));
        store.dismiss(&key, "one");
        assert_eq!(
            store.delivery_keys("host", None),
            std::slice::from_ref(&failed)
        );
        assert!(store.delivery_keys("host", Some("other")).is_empty());
        store.drain_delivery_changed();
        store.dismiss(&failed, "one");
        assert!(store.delivery_keys("host", None).is_empty());
        assert!(store.drain_delivery_changed().contains("host"));
    }

    #[test]
    fn completed_fork_releases_only_an_empty_draft_and_keeps_concurrent_edits_on_disk() {
        let mut store = DraftStore::default();
        store.load(&json!({}));
        let key = draft_key("host", "workspace", "fork");
        for edit in [
            json!({}),
            json!({"text":"next"}),
            json!({"images":[{"blobId":"photo"}]}),
            json!({"attachments":[{"id":"new-file"}]}),
            json!({"queue":[{"messageId":"next"}]}),
        ] {
            store.update(&key, json!({"text":"send","attachments":[{"contextKind":"chat_history","text":"previous"}],"images":[],"queue":[]}));
            let submitted = store.snapshot(&key);
            store.update(
                &key,
                json!({"pending":submitted, "text":"","attachments":[],"images":[]}),
            );
            assert!(!store.discard_empty_fork(&key));
            store.update(&key, edit.clone());
            store.acknowledge(&key, &submitted);
            let empty = edit == json!({});
            assert_eq!(store.discard_empty_fork(&key), empty);
            let saved = store.take_save().unwrap();
            let draft = &saved["drafts"][&key];
            assert_eq!(draft.is_null(), empty);
            for (field, value) in edit.as_object().unwrap() {
                assert_eq!(&draft[field], value);
            }
        }
    }

    #[test]
    fn inbound_share_stays_unsent_and_survives_an_older_send_acknowledgement() {
        let mut store = DraftStore::default();
        let key = draft_key("host", "directory", "session");
        store.load(&json!({}));
        store.update(
            &key,
            json!({"text":"existing", "attachments":[{"id":"old"}]}),
        );
        let submitted = json!({
            "messageId":"before-share", "editorGeneration":store.draft(&key)["editorGeneration"]
        });
        store.update(&key, json!({"pending":submitted}));
        store.append_shared(
            &key,
            "https://example.org",
            vec![json!({"blobId":"image"})],
            vec![json!({"id":"document"})],
        );
        assert_eq!(store.draft(&key)["pending"], submitted);
        store.acknowledge(&key, &submitted);
        let draft = store.draft(&key);
        assert_eq!(draft["text"], "existing\n\nhttps://example.org");
        assert_eq!(draft["images"][0]["blobId"], "image");
        assert_eq!(
            draft["attachments"],
            json!([{"id":"old"}, {"id":"document"}])
        );
        assert_eq!(draft["queue"], json!([]));
        assert!(draft.get("pending").is_none());
    }

    #[test]
    fn inline_identity_survives_typing_and_attachment_reordering() {
        let mut store = DraftStore::default();
        let image = json!({"data": "A".repeat(128 * 1024), "mimeType": "image/png"});
        let blob = json!({"blobId": "other"});
        store.load(&json!({"drafts":{"key":{"images":[blob, image]}}}));
        let snapshot = store.draft_snapshot("key");
        let identity = store.image_identity("key", 1).unwrap().clone();
        assert!(Rc::ptr_eq(&snapshot, &store.draft_snapshot("key")));

        store.update("key", json!({"text":"new"}));
        assert!(Rc::ptr_eq(
            &identity,
            store.image_identity("key", 1).unwrap()
        ));
        assert!(get(&snapshot, "text").is_null());
        drop(snapshot);

        store.update("key", json!({"images":[image, blob]}));
        assert!(Rc::ptr_eq(
            &identity,
            store.image_identity("key", 0).unwrap()
        ));
        let submitted = store.snapshot("key");
        store.acknowledge("key", &submitted);
        assert!(store.image_identity("key", 0).is_none());
        assert!(list_ref(get(store.draft("key"), "images")).is_empty());
    }
}
