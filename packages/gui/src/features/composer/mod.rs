//! Composer and delivery (owner: ComposerDelivery). Message admission, durable drafts and
//! retained attachments, exact-ID receipts and queues, agent creation and recovery, agent
//! configuration, suggestions and the native composer surfaces. See
//! `chat-composer-api.md` for the ChatTimeline boundary.

pub mod agent_form;
pub mod attachments;
pub mod autocomplete;
pub mod blobs;
pub mod controller;
pub mod controls_model;
pub mod creation;
pub mod delivery;
pub mod drafts;
pub mod forge;
pub mod i18n;
pub mod json;
mod markup;
pub mod model_picks;
pub mod ops;
pub mod service;
pub mod state_keys;
pub(crate) mod suggestions;
pub mod ui;

pub use controller::{AgentSnapshot, ComposerCommand, ComposerKind, ComposerTarget};
pub use ui::creation_panel::{
    CreationPanel, CreationPanelRef, CreationPanelWidgetExt, CreationPanelWidgetRefExt,
};
pub use ui::panel::{
    ComposerAction, ComposerPanel, ComposerPanelRef, ComposerPanelWidgetExt,
    ComposerPanelWidgetRefExt, SideBadge,
};

use crate::common::UiContext;
use json::*;
use makepad_widgets::{Cx, Texture};
use serde_json::{Value, json};

pub fn live_design(cx: &mut Cx) {
    ui::live_design(cx);
}

/// Shell hook: once per core event batch, before widget dispatch (Flutter `ChatDelivery`
/// attached per client). Delivery, receipts, creation recovery and draft persistence run
/// here whether or not any composer is visible.
pub fn handle_core_events(cx: &mut Cx, ui: &mut UiContext) {
    service::with(|svc| svc.handle_core_events(cx, ui));
}

/// Shell hook on `Event::Signal`: background blob work (image store/decode, file stats).
/// Owning composer panels see the service revision; other texture consumers poll
/// `texture_revision` after drawing a placeholder.
pub fn poll_background(cx: &mut Cx) {
    service::with(|svc| svc.poll_background(cx));
}

/// Changes whenever a decoded image texture is installed.
pub fn texture_revision() -> u64 {
    service::with(|svc| svc.texture_revision())
}

/// Count of `image_texture` misses so far; a consumer that reads it before and after its
/// draw knows it drew a placeholder and should redraw when `texture_revision` changes.
pub fn texture_misses() -> u64 {
    service::with(|svc| svc.texture_misses())
}

/// Shell hook before quitting/closing a window: persist the drafts now and report a send or
/// upload in flight, or a persistence failure, that must keep the window open.
pub fn flush_drafts(ui: &UiContext) -> Result<(), String> {
    service::with(|svc| svc.flush_for_quit(ui))
}

pub(crate) fn request_stop(ui: &UiContext, host: &str, agent_id: &str, agent: &Value) {
    service::with(|svc| svc.request_stop(&ui.core, host, agent_id, agent));
}

/// Pending and sending outgoing prompts of this agent not yet echoed by the timeline.
pub fn outgoing_rows(
    host_id: &str,
    workspace_id: &str,
    agent_id: &str,
    echoed: &dyn Fn(&str) -> bool,
) -> Vec<Value> {
    let key = drafts::draft_key(host_id, workspace_id, agent_id);
    service::with(|svc| {
        let Some(draft) = svc.drafts.peek(&key) else {
            return Vec::new();
        };
        let draft = &draft.fields;
        let outgoing = std::iter::once(&draft["pending"]).chain(
            list_ref(&draft["queue"])
                .iter()
                .filter(|m| m["state"] == "sending"),
        );
        let mut seen = Vec::new();
        let mut rows = Vec::new();
        for message in outgoing {
            let id = s(&message["messageId"]);
            if id.is_empty() || echoed(id) || seen.contains(&id) {
                continue;
            }
            seen.push(id);
            let timestamp = s(&message["createdAt"]).to_owned();
            let timestamp = if timestamp.is_empty() {
                ops::now_rfc3339()
            } else {
                timestamp
            };
            rows.push(json!({
                "clientMessageId": id,
                "pending": true,
                "timestamp": timestamp,
                "item": {
                    "type": "user_message",
                    "text": s(&message["text"]),
                    "images": list_ref(&message["images"]),
                    "attachments": list_ref(&message["attachments"]),
                    "clientMessageId": id,
                },
            }));
        }
        rows
    })
}

/// Changes whenever any draft's pending/queue changes (timeline row-model cache key).
pub fn outgoing_revision() -> u64 {
    service::with(|svc| svc.drafts.outgoing_revision())
}

/// The running turn footer's delivery note (`draft.pending`, or a sending/unacknowledged
/// queue entry).
pub fn has_pending_delivery(host_id: &str, workspace_id: &str, agent_id: &str) -> bool {
    let key = drafts::draft_key(host_id, workspace_id, agent_id);
    service::with(|svc| {
        svc.drafts.peek(&key).is_some_and(|draft| {
            non_empty_obj(&draft.fields["pending"])
                || list_ref(&draft.fields["queue"])
                    .iter()
                    .any(|q| matches!(s(&q["state"]), "sending" | "unacknowledged"))
        })
    })
}

/// composer-restore.tsx restoreComposerTextIfEmpty (after a conversation rewind).
pub fn restore_text_if_empty(
    cx: &mut Cx,
    host_id: &str,
    workspace_id: &str,
    agent_id: &str,
    text: &str,
) {
    let key = drafts::draft_key(host_id, workspace_id, agent_id);
    let restored = service::with(|svc| {
        if !svc.drafts.draft(&key).text().is_empty() {
            return false;
        }
        svc.drafts.edit_text(&key, text.into());
        svc.after_mutation();
        true
    });
    if restored {
        // The revision bump reaches the owning ComposerPanel in its `handle_event` sync;
        // guarantee it an event so it re-syncs and redraws itself.
        cx.new_next_frame();
    }
}

/// A fork owns a new draft. Keeping its attachment in the tab target as well
/// would copy the whole conversation on layout saves, even after removal.
pub(crate) fn seed_fork_draft(
    host: &str,
    workspace: &str,
    config: Value,
    attachment: Value,
) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let key = drafts::draft_key(host, workspace, &id);
    let mut fields = json!({"draft":true});
    fields["config"] = config;
    fields["attachments"] = Value::Array(vec![attachment]);
    service::with(|svc| {
        svc.drafts.update(&key, fields);
        svc.after_mutation();
        svc.save_pending();
    });
    id
}

/// Insert reviewed content into this exact session without touching its delivery queue.
pub(crate) fn append_shared_content(
    cx: &mut Cx,
    target: &crate::common::PanelTarget,
    text: &str,
    images: Vec<Value>,
    attachments: Vec<Value>,
) -> bool {
    let Some(agent) = target
        .id
        .as_deref()
        .filter(|id| target.kind == "agent" && !id.is_empty())
    else {
        return false;
    };
    if text.is_empty() && images.is_empty() && attachments.is_empty() {
        return false;
    }
    let key = drafts::draft_key(&target.server_id, &target.workspace_id, agent);
    let inserted = service::with(|svc| {
        if !svc.drafts.is_loaded() {
            return false;
        }
        svc.drafts.append_shared(&key, text, images, attachments);
        svc.after_mutation();
        true
    });
    if inserted {
        cx.new_next_frame();
    }
    inserted
}

fn extension_draft_text(current: &str, addition: &str) -> String {
    let separator = if current.is_empty() || current.ends_with("\n\n") {
        ""
    } else if current.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    let mut draft = String::with_capacity(current.len() + separator.len() + addition.len());
    draft.push_str(current);
    draft.push_str(separator);
    draft.push_str(addition);
    draft
}

#[test]
fn plugin_ui_draft_preserves_existing_whitespace_and_adds_a_paragraph() {
    for (draft, expected) in [
        ("", "점검"),
        ("before ", "before \n\n점검"),
        ("before\n", "before\n\n점검"),
        ("before\n\n", "before\n\n점검"),
    ] {
        assert_eq!(extension_draft_text(draft, "점검"), expected);
    }
}

/// SentUserMessages.lookup.
pub fn sent_message_attachments(
    host: &str,
    agent_id: &str,
    client_message_id: &str,
) -> Option<Value> {
    service::with(|svc| svc.sent_lookup(host, agent_id, client_message_id))
}

/// A stable cached texture for a composer image reference (`{blobId}` or legacy inline
/// `{data}`); None while it decodes off the GUI thread.
pub fn image_texture(_cx: &mut Cx, image: &Value, thumbnail: bool) -> Option<Texture> {
    let identity = blobs::ImageContent::from_value(image).map(blobs::ImageContent::identity);
    service::with(|svc| {
        let texture = svc
            .blobs
            .texture(image, identity.as_ref(), thumbnail)
            .ok()
            .flatten()
            .map(|(texture, _)| texture);
        if texture.is_none() {
            svc.note_texture_miss();
        }
        texture
    })
}

pub fn create_handoff_active(host_id: &str, agent_id: &str) -> bool {
    service::with(|svc| svc.handoff_active(host_id, agent_id))
}

pub fn clear_create_handoff(host_id: &str, agent_id: &str) {
    service::with(|svc| svc.clear_handoff(host_id, agent_id));
}

/// Files "attach to chat" (Flutter `ChatDrafts.addAttachments`): the workspace's selected
/// composer takes them; `intent_id` makes a repeated intent idempotent.
pub fn add_workspace_attachments(
    host_id: &str,
    workspace_id: &str,
    attachments: Vec<Value>,
    intent_id: Option<String>,
) {
    service::with(|svc| {
        svc.drafts
            .add_attachments(host_id, workspace_id, attachments, intent_id.as_deref());
        svc.after_mutation();
    });
}
