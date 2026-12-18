//! The timeline's only link to `features::composer` (chat-composer-api.md).
//! A different final composer signature changes this file alone.

use crate::features::composer;
use makepad_widgets::{Cx, Texture};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;
use std::rc::Rc;

pub(super) use composer::agent_form::provider_scope;
pub(super) use composer::delivery::{managed_child_running, provider_children_running};
pub(super) use composer::{request_stop, seed_fork_draft};

pub use composer::{
    AgentSnapshot, ComposerAction, ComposerCommand, ComposerKind, ComposerPanelWidgetRefExt,
    ComposerTarget, SideBadge,
};

/// stream.ts produceUserMessage "existing" (SentUserMessages.lookup).
pub(super) fn sent_attachments(
    host_id: &str,
    agent_id: &str,
    client_message_id: &str,
) -> Option<Value> {
    composer::sent_message_attachments(host_id, agent_id, client_message_id)
}

/// Project canonical, provider-held and optimistic copies in that order. A
/// receipt settles delivery only; the canonical row decides transcript position.
pub(super) fn project_outgoing(
    host_id: &str,
    workspace_id: &str,
    agent_id: &str,
    agent: &Value,
    running: bool,
    entries: &mut Cow<'_, [Rc<Value>]>,
) -> Vec<Value> {
    if agent["queuedMessages"].as_array().is_none_or(Vec::is_empty)
        && !has_pending_delivery(host_id, workspace_id, agent_id)
    {
        return Vec::new();
    }
    let mut seen: HashSet<String> = entries
        .iter()
        .filter(|row| row["item"]["type"] == "user_message")
        .filter_map(|row| {
            row["item"]["clientMessageId"]
                .as_str()
                .or_else(|| row["clientMessageId"].as_str())
                .or_else(|| row["item"]["messageId"].as_str())
                .map(str::to_owned)
        })
        .collect();
    let mut queued = super::layout::queued_messages(agent, &seen);
    queued.retain_mut(|entry| {
        let Some(client) = entry["clientMessageId"].as_str() else {
            return true;
        };
        if !seen.insert(client.to_owned()) {
            return false;
        }
        if let Some(mut local) = sent_attachments(host_id, agent_id, client) {
            entry["item"]["images"] = local["images"].take();
            entry["item"]["attachments"] = local["attachments"].take();
        }
        true
    });
    for row in composer::outgoing_rows(host_id, workspace_id, agent_id, &|id| seen.contains(id)) {
        if running || !queued.is_empty() {
            queued.push(row);
        } else {
            entries.to_mut().push(Rc::new(row));
        }
    }
    queued
}

#[test]
fn interjection_projection_never_splits_a_stream_or_duplicates_an_echo() {
    use serde_json::json;
    let agent = uuid::Uuid::new_v4().to_string();
    let key = composer::drafts::draft_key("host", "ws", &agent);
    composer::service::with(|svc| {
        svc.drafts.update(
            &key,
            json!({
                "pending":{"messageId":"new","text":"new"},
                "queue":[{"state":"queued","messageId":"future","text":"later"}]
            }),
        );
    });
    let history = [
        Rc::new(json!({"item":{"type":"user_message","messageId":"echoed"}})),
        Rc::new(json!({"item":{"type":"assistant_message","text":"still streaming"}})),
    ];
    let mut entries = Cow::Borrowed(history.as_slice());
    let provider = json!({"queuedMessages":[
        {"clientMessageId":"echoed","text":"echoed"},
        {"clientMessageId":"old","text":"old"},
        {"clientMessageId":"old","text":"old"}
    ]});
    for running in [true, false] {
        let queue = project_outgoing("host", "ws", &agent, &provider, running, &mut entries);
        assert_eq!(entries.last().unwrap()["item"]["text"], "still streaming");
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0]["item"]["text"], "old");
        assert_eq!(queue[1]["item"]["text"], "new");
    }
    let mut idle = Cow::Borrowed(history.as_slice());
    let queue = project_outgoing("host", "ws", &agent, &Value::Null, false, &mut idle);
    assert!(queue.is_empty());
    assert_eq!(idle.last().unwrap()["item"]["text"], "new");
    entries.to_mut().push(Rc::new(
        json!({"item":{"type":"user_message","clientMessageId":"new"}}),
    ));
    let queue = project_outgoing("host", "ws", &agent, &provider, true, &mut entries);
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0]["clientMessageId"], "old");
    assert!(has_pending_delivery("host", "ws", &agent));
}

pub fn outgoing_revision() -> u64 {
    composer::outgoing_revision()
}

pub fn has_pending_delivery(host_id: &str, workspace_id: &str, agent_id: &str) -> bool {
    composer::has_pending_delivery(host_id, workspace_id, agent_id)
}

pub fn restore_text_if_empty(
    cx: &mut Cx,
    host_id: &str,
    workspace_id: &str,
    agent_id: &str,
    text: &str,
) {
    composer::restore_text_if_empty(cx, host_id, workspace_id, agent_id, text);
}

/// Retained composer blob or legacy inline image → cached texture.
pub fn image_texture(cx: &mut Cx, image: &Value, thumbnail: bool) -> Option<Texture> {
    composer::image_texture(cx, image, thumbnail)
}

pub(super) use composer::blobs::ImageContent as OriginalContent;

pub(super) fn read_original_blob(id: &str) -> Result<composer::attachments::ImageBytes, String> {
    composer::blobs::read_blob(&composer::state_keys::blob_dir(), id)
}

/// AttachmentPill.label: the attachment's title and secondary label.
pub fn attachment_label(attachment: &Value) -> (String, Option<String>) {
    let (label, secondary, _) = composer::attachments::describe(attachment);
    (label, secondary)
}

/// The catalog model `model_id` of `provider` (label, thinkingOptions) in the
/// panel's providers snapshot (AgentControlsModel.modelLabel source).
pub fn model_entry<'a>(
    providers: &'a [Value],
    provider: &str,
    model_id: &str,
) -> Option<&'a Value> {
    if model_id.is_empty() {
        return None;
    }
    let entry = composer::agent_form::provider_entry(providers, provider)?;
    composer::controls_model::models_of(entry)
        .into_iter()
        .find(|m| m.get("id").and_then(Value::as_str) == Some(model_id))
}

/// The provider snapshot's icon SVG (`iconSvg`) for ProviderIcon.
pub fn provider_svg(providers: &[Value], provider: &str) -> Option<String> {
    composer::agent_form::provider_entry(providers, provider)?
        .get("iconSvg")?
        .as_str()
        .map(str::to_owned)
}

/// providerEntries: the snapshot payload's entries (compact snapshots expanded).
pub fn provider_entries(payload: &Value) -> Vec<Value> {
    composer::agent_form::provider_entries(payload)
}

/// agent-panel.tsx findActiveCreateHandoff.
pub fn create_handoff_active(host_id: &str, agent_id: &str) -> bool {
    composer::create_handoff_active(host_id, agent_id)
}

pub(super) fn handoff_preview(
    host_id: &str,
    agent_id: &str,
) -> Option<Rc<composer::creation::StartingChat<'static>>> {
    composer::service::with(|svc| svc.handoff_preview(host_id, agent_id))
}

pub fn clear_create_handoff(host_id: &str, agent_id: &str) {
    composer::clear_create_handoff(host_id, agent_id);
}

pub fn target(
    host_id: &str,
    workspace_id: &str,
    cwd: &str,
    agent_id: &str,
    subagent: bool,
    tab_key: &str,
    data: Value,
) -> ComposerTarget {
    ComposerTarget {
        kind: if subagent {
            ComposerKind::ProviderSubagent
        } else {
            ComposerKind::Agent
        },
        host_id: host_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        cwd: cwd.to_owned(),
        id: agent_id.to_owned(),
        tab_key: tab_key.to_owned(),
        data,
    }
}

pub fn snapshot(
    agent: std::sync::Arc<Value>,
    running: bool,
    execution_authorized: bool,
    has_pending_permissions: bool,
) -> AgentSnapshot {
    AgentSnapshot {
        agent,
        running,
        execution_authorized,
        has_pending_permissions,
        ..AgentSnapshot::default()
    }
}
