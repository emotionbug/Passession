use serde_json::{Map, Value, json};

/// Whitelist the wire projection; configuration, owner, and provider MCP credentials remain internal.
pub(crate) fn snapshot_payload(agent: &Value) -> Value {
    project_snapshot(agent, true)
}

/// A directory sync can cover thousands of agents. Only a session observer
/// needs job output and run-specific controls.
pub(super) fn directory_payload(agent: &Value) -> Value {
    project_snapshot(agent, false)
}

fn stored_snapshot(agent: &Value) -> bool {
    agent["_live"] == false || (agent.get("lifecycle").is_none() && agent.get("status").is_none())
}

fn permits_live_jobs(agent: &Value, stored: bool, status: &Value) -> bool {
    !stored && agent["archivedAt"].is_null() && status != "closed" && agent["internal"] != true
}

pub(super) fn session_jobs<'a>(
    agent: &'a Value,
    listed: &Value,
) -> (Option<&'a Value>, Option<&'a Value>) {
    let live = agent.get("liveProviderTasks").filter(|tasks| {
        tasks.is_array() && permits_live_jobs(agent, stored_snapshot(agent), &listed["status"])
    });
    let history = agent
        .get(crate::agent::job_history::KEY)
        .filter(|rows| rows.is_array() && agent["internal"] != true);
    (live, history)
}

fn project_snapshot(agent: &Value, session: bool) -> Value {
    let stored = stored_snapshot(agent);
    let config = &agent["config"];
    let attention = agent.get("attention").unwrap_or(agent);
    let requires_attention = attention["requiresAttention"] == true;
    let thinking = config
        .get("thinkingOptionId")
        .or_else(|| agent.get("thinkingOptionId"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut runtime = project_fields(
        &agent["runtimeInfo"],
        &[
            "provider",
            "sessionId",
            "model",
            "thinkingOptionId",
            "modeId",
            "extra",
        ],
    );
    let live = !stored && agent["status"] != "closed" && agent["lifecycle"] != "closed";
    // Live directory upserts replace the open chat's agent, including its
    // composer settings. Only closed or stored agents lack those controls.
    if !live && let Some(extra) = runtime.get_mut("extra").and_then(Value::as_object_mut) {
        extra.remove("ompThinkingOptions");
        extra.remove("ompSession");
        extra.remove("ompPaused");
        extra.remove("ompPasteAutoFileThreshold");
    }
    // Use the existing optional provider extension map. History/saved snapshots
    // cannot grant live chrome, and older clients can ignore this extra key.
    if session
        && !stored
        && let Some(ui) = agent
            .get(crate::providers::pi_omp::extension_ui::SNAPSHOT_KEY)
            .filter(|value| value.is_object())
    {
        if !runtime["provider"].is_string() {
            runtime["provider"] = agent["provider"].clone();
        }
        if runtime.get("sessionId").is_none() {
            runtime["sessionId"] = agent["persistence"]["sessionId"].clone();
        }
        runtime["extra"]["ompExtensionUi"] = ui.clone();
    }
    let effective = crate::directory_sync::resolve_effective_thinking_option_id(
        Some(&runtime),
        Some(&thinking),
    );
    let status = agent
        .get("lifecycle")
        .or_else(|| agent.get("status"))
        .or_else(|| agent.get("lastStatus"))
        .cloned()
        .unwrap_or(Value::Null);
    let updated = agent
        .get("updatedAt")
        .or_else(|| agent.get("lastActivityAt"))
        .unwrap_or(&agent["createdAt"]);
    let mut out = json!({
        "id":agent["id"], "provider":agent["provider"], "cwd":agent["cwd"],
        "model":config.get("model").or_else(||agent.get("model")),
        "thinkingOptionId":thinking,"effectiveThinkingOptionId":effective,
        "createdAt":agent["createdAt"],"updatedAt":updated,"lastUserMessageAt":agent["lastUserMessageAt"],
        "status":status,"currentModeId":agent.get("currentModeId").or_else(||agent.get("lastModeId")),
        "availableModes":agent.get("availableModes").filter(|v|v.is_array()).cloned().unwrap_or_else(||json!([])),
        "pendingPermissions":agent.get("pendingPermissions").filter(|v|v.is_array()).cloned().unwrap_or_else(||json!([])),
        "title":agent.get("title").or_else(||config.get("title")), "archivedAt":agent["archivedAt"],
        "requiresAttention":requires_attention,
        "attentionReason":if requires_attention || stored {attention["attentionReason"].clone()} else {Value::Null},
        "attentionTimestamp":if requires_attention || stored {attention["attentionTimestamp"].clone()} else {Value::Null},
        "labels":agent["labels"].as_object().map(|labels|labels.iter().filter(|(_,v)|v.is_string()).map(|(k,v)|(k.clone(),v.clone())).collect::<Map<_,_>>()).unwrap_or_default()
    });
    out["capabilities"] = agent.get("capabilities").filter(|v|v.is_object()).cloned().unwrap_or_else(||json!({
        "supportsStreaming":false,"supportsSessionPersistence":true,"supportsDynamicModes":false,"supportsMcpServers":false,
        "supportsReasoningStream":false,"supportsToolInvocations":true,"supportsRewindConversation":false,"supportsRewindFiles":false,"supportsRewindBoth":false
    }));
    let live_jobs = permits_live_jobs(agent, stored, &status);
    if !stored {
        out["features"] = agent
            .get("features")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([]));
        if !live && let Some(features) = out["features"].as_array_mut() {
            features.retain(|feature| feature["id"] != "omp_plan_mode");
        }
        if status != "closed"
            && let Some(queued) = agent.get("queuedMessages").filter(|v| v.is_array())
        {
            out["queuedMessages"] = queued.clone();
        }
        out["activeTurn"] = agent.get("activeTurn").cloned().unwrap_or_else(|| {
            if let Some(turn) = agent.get("activeTurnId").filter(|v| v.is_string()) {
                json!({"turnId":turn,"startedAt":agent["activeTurnStartedAt"]})
            } else {
                Value::Null
            }
        });
        if out["activeTurn"].is_null()
            && let Some(turn) = agent.get("lastTurnId").filter(|v| v.is_string())
        {
            out["lastTurnId"] = turn.clone();
        }
    }
    for key in [
        "workspaceId",
        "lastError",
        "internal",
        "providerUnavailable",
        "snapshotAvailability",
        "preparation",
    ] {
        if let Some(value) = agent.get(key).filter(|v| !v.is_null() && **v != false) {
            out[key] = value.clone();
        }
    }
    if !runtime.as_object().unwrap().is_empty() {
        out["runtimeInfo"] = runtime;
    }
    if session {
        let (offers, history) = session_jobs(agent, &out);
        if let Some(offers) = offers {
            out["liveProviderTasks"] = offers.clone();
        }
        if let Some(history) = history {
            out[crate::agent::job_history::KEY] = history.clone();
        }
    }
    if agent["internal"] != true
        && let Some(summary) = crate::agent::job_history::summary(agent, live_jobs)
    {
        out["backgroundWorkSummary"] = summary;
    }
    let usage_fields = [
        "inputTokens",
        "cachedInputTokens",
        "outputTokens",
        "totalCostUsd",
        "contextWindowMaxTokens",
        "contextWindowUsedTokens",
    ];
    if agent["lastUsage"].is_object()
        && usage_fields
            .iter()
            .all(|key| agent["lastUsage"][*key].is_null() || agent["lastUsage"][*key].is_number())
    {
        let usage = project_fields(&agent["lastUsage"], &usage_fields);
        if !usage.as_object().unwrap().is_empty() {
            out["lastUsage"] = usage;
        }
    }
    if agent["_providerAvailable"] == false {
        out["providerUnavailable"] = json!(true);
    }
    out["persistence"] = if agent["persistence"].is_object() && out["providerUnavailable"] != true {
        let mut handle = project_fields(
            &agent["persistence"],
            &["provider", "sessionId", "nativeHandle", "metadata"],
        );
        if let Some(metadata) = handle.get_mut("metadata").and_then(Value::as_object_mut) {
            metadata.remove("mcpServers");
            if metadata.is_empty() {
                handle.as_object_mut().unwrap().remove("metadata");
            }
        }
        handle
    } else {
        Value::Null
    };
    out
}
fn project_fields(source: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|key| {
                source
                    .get(*key)
                    .map(|value| ((*key).to_owned(), value.clone()))
            })
            .collect(),
    )
}

pub(crate) fn serialize_stream_event(event: &Value) -> Option<Value> {
    project_event(event, false)
}

fn project_event(event: &Value, lazy: bool) -> Option<Value> {
    let fields: &[&str] = match event["type"].as_str()? {
        "thread_started" => &["type", "provider", "sessionId"],
        "turn_started" => &["type", "provider", "turnId"],
        "turn_completed" => &["type", "provider", "turnId", "usage"],
        "turn_failed" => &["type", "provider", "turnId", "error", "code", "diagnostic"],
        "turn_canceled" => &["type", "provider", "turnId", "reason"],
        "timeline" => {
            let mut projected = project_fields(event, &["type", "provider"]);
            if let Some(item) = event.get("item") {
                projected["item"] = crate::agent::tool_details::display_item(item, lazy);
            }
            if let Some(turn) = event.get("turnId") {
                projected["turnId"] = turn.clone();
            }
            return Some(projected);
        }
        "permission_requested" => &["type", "provider", "request"],
        "permission_resolved" => &["type", "provider", "requestId", "resolution"],
        "attention_required" => &[
            "type",
            "provider",
            "reason",
            "timestamp",
            "shouldNotify",
            "notification",
        ],
        _ => return None,
    };
    let mut projected = project_fields(event, fields);
    if event["type"] == "attention_required" && projected.get("shouldNotify").is_none() {
        projected["shouldNotify"] = json!(false);
    }
    Some(projected)
}

pub(in crate::agent) fn stream_message(output: &Value) -> Option<Value> {
    project_stream_message(output, false)
}

pub(super) fn project_stream_message(output: &Value, lazy: bool) -> Option<Value> {
    let lazy = lazy && output["seq"].is_number() && output["epoch"].is_string();
    let event = project_event(&output["event"], lazy)?;
    let mut payload = json!({"agentId":output["agentId"].as_str().unwrap_or_default()});
    payload["event"] = event;
    payload["timestamp"] = output
        .get("timestamp")
        .cloned()
        .unwrap_or_else(|| json!(super::super::now()));
    for key in ["seq", "epoch"] {
        if let Some(value) = output.get(key) {
            payload[key] = value.clone();
        }
    }
    let mut message = json!({"type":"agent_stream"});
    message["payload"] = payload;
    Some(message)
}

pub(crate) fn project_legacy_event(
    context: &crate::transport::RequestContext,
    message: &Value,
) -> Option<Value> {
    if context.is_modern() {
        return None;
    }
    let supports = |name: &str| {
        context
            .capabilities()
            .as_array()
            .is_some_and(|values| values.iter().any(|v| v == name))
            || context.capabilities()[name] == true
    };
    let item_allowed = |item: &Value| match item["type"].as_str() {
        Some("notification") => supports("timeline_notifications"),
        Some("plugin") => supports("plugin_timeline_items"),
        _ => true,
    };
    let mut projected = message.clone();
    match message["type"].as_str()? {
        "agent_stream" => {
            if supports("selective_agent_timeline") {
                return None;
            }
            let event = &message["payload"]["event"];
            if event["type"] == "timeline" && !item_allowed(&event["item"]) {
                return None;
            }
            let lazy = supports("lazy_tool_details")
                && message["payload"]["seq"].is_number()
                && message["payload"]["epoch"].is_string();
            projected["payload"]["event"] = project_event(event, lazy)?;
        }
        "agent.timeline.replacement" if !supports("timeline_replacement_invalidation") => {
            return None;
        }
        "agent.provider_subagents.update" => {
            if !supports("provider_subagents") {
                return None;
            }
            if message["payload"]["kind"] == "timeline"
                && (!supports("projected_subagent_timeline")
                    || !item_allowed(&message["payload"]["item"]))
            {
                return None;
            }
        }
        "agent_update" if message["payload"]["kind"] == "upsert" => {
            projected["payload"]["agent"] = snapshot_payload(&message["payload"]["agent"]);
        }
        "agent_update"
        | "agent_attention_required"
        | "agent_permission_request"
        | "agent_permission_resolved"
        | "activity_log"
        | "agent.timeline.replacement" => {}
        _ => return None,
    }
    Some(projected)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strips_private_configuration_and_mcp_handles() {
        let result = snapshot_payload(
            &json!({"id":"a","config":{"model":"m","env":{"SECRET":"value"},"title":"Title"},"owner":{"token":"private"},"persistence":{"provider":"claude","sessionId":"s","metadata":{"mcpServers":{"password":"secret"},"cwd":"/tmp"}},"runtimeInfo":{"provider":"claude","sessionId":"s","thinkingOptionId":"  high  "},"lifecycle":"idle"}),
        );
        assert!(result.get("config").is_none());
        assert!(result.get("owner").is_none());
        assert_eq!(result["persistence"]["metadata"], json!({"cwd":"/tmp"}));
        assert_eq!(result["effectiveThinkingOptionId"], "high");
        assert_eq!(result["title"], "Title");
    }
    #[test]
    fn explicit_runtime_null_overrides_configured_thinking() {
        let result = snapshot_payload(
            &json!({"config":{"thinkingOptionId":"high"},"runtimeInfo":{"thinkingOptionId":null},"lastStatus":"closed","labels":{"valid":"yes","invalid":3}}),
        );
        assert!(result["effectiveThinkingOptionId"].is_null());
        assert_eq!(result["labels"], json!({"valid":"yes"}));
        assert!(result.get("activeTurn").is_none());
    }
    #[test]
    fn unavailable_stored_provider_does_not_advertise_resumption() {
        let result = snapshot_payload(
            &json!({"_live":false,"_providerAvailable":false,"lifecycle":"closed","status":"closed","persistence":{"provider":"removed-provider","sessionId":"session"},"features":[{"id":"private"}]}),
        );
        assert_eq!(result["providerUnavailable"], true);
        assert!(result["persistence"].is_null());
        assert!(result.get("features").is_none());
        assert!(result.get("activeTurn").is_none());
    }

    #[test]
    fn omp_directory_updates_keep_live_composer_settings_but_not_stored_ones() {
        let mut agent = json!({"lifecycle":"idle", "features":[{"id":"omp_plan_mode","value":true}],
            "runtimeInfo":{"model":"p/m","extra":{"ompSession":{"computerActive":true},
                "ompThinkingOptions":[{"id":"high"}],"ompPasteAutoFileThreshold":2000,"ompPaused":true}}});
        let updated = directory_payload(&agent);
        assert_eq!(updated["runtimeInfo"], agent["runtimeInfo"]);
        assert_eq!(updated["features"][0]["value"], true);
        agent["_live"] = json!(false);
        assert_eq!(directory_payload(&agent)["runtimeInfo"]["extra"], json!({}));
        agent["_live"] = json!(true);
        agent["lifecycle"] = json!("closed");
        for closed in [snapshot_payload(&agent), directory_payload(&agent)] {
            assert_eq!(closed["runtimeInfo"]["extra"], json!({}));
            assert_eq!(closed["features"], json!([]));
        }
    }

    #[test]
    fn omp_extension_ui_uses_an_optional_provider_extra() {
        use crate::providers::pi_omp::extension_ui::SNAPSHOT_KEY;
        use psess_protocol::wire::{Direction, validate_session};

        let mut live = json!({
            "id":"a","provider":"custom-omp","cwd":"/tmp","lifecycle":"idle",
            "createdAt":"2026-11-22T00:00:00Z","updatedAt":"2026-11-22T00:00:00Z",
            "runtimeInfo":{"provider":"custom-omp","sessionId":"native",
                "extra":{"otherProviderData":true}}
        });
        let response = |agent| {
            json!({"type":"fetch_agent_response",
            "payload":{"requestId":"r","agent":agent,"error":null}})
        };
        validate_session(&response(snapshot_payload(&live)), Direction::Outbound).unwrap();

        live[SNAPSHOT_KEY] = json!({"statuses":{"ext":"Ready"}});
        let projected = snapshot_payload(&live);
        assert!(projected.get(SNAPSHOT_KEY).is_none());
        assert_eq!(
            projected["runtimeInfo"]["extra"],
            json!({
                "otherProviderData":true,"ompExtensionUi":{"statuses":{"ext":"Ready"}}
            })
        );
        validate_session(&response(projected), Direction::Outbound).unwrap();

        live["_live"] = json!(false);
        assert!(
            snapshot_payload(&live)["runtimeInfo"]["extra"]
                .get("ompExtensionUi")
                .is_none()
        );
    }
    #[test]
    fn stream_projection_excludes_internal_lifecycle_events() {
        assert!(
            serialize_stream_event(
                &json!({"type":"runtime_info","provider":"claude","private":"value"})
            )
            .is_none()
        );
        let event = serialize_stream_event(&json!({"type":"turn_completed","provider":"claude","turnId":"turn","timestamp":"internal","usage":{"inputTokens":1}})).unwrap();
        assert!(event.get("timestamp").is_none());
        assert_eq!(event["usage"]["inputTokens"], 1);
    }

    #[test]
    fn lazy_tool_details_keep_progress_media_and_inline_messages_but_not_hidden_payloads() {
        let event = |name: &str, detail: Value| {
            json!({
                "agentId":"a","seq":17,"epoch":"epoch","timestamp":"2026-01-01T00:00:00.000Z",
                "event":{"type":"timeline","provider":"omp","turnId":"turn","item":{
                    "type":"tool_call","callId":"id","name":name,"status":"running","detail":detail
                }}
            })
        };
        let shell = event(
            "bash",
            json!({"type":"shell","command":"test","output":"hidden\nfirst\r42% complete\n"}),
        );
        let lazy = project_stream_message(&shell, true).unwrap();
        assert_eq!(
            lazy["payload"]["event"]["item"]["detail"]["output"],
            "42% complete"
        );
        assert_eq!(lazy["payload"]["seq"], 17);
        assert_eq!(
            stream_message(&shell).unwrap()["payload"]["event"]["item"],
            shell["event"]["item"]
        );
        let mut eval = event(
            "eval",
            json!({"type":"unknown","input":{"title":"Preview","code":"hidden input"},
            "output":{"content":[{"type":"text","text":"hidden output"},{"type":"image","uri":"file:///preview.png"}]}}),
        );
        eval["event"]["item"]["metadata"] = json!({"ompFileChanges":[{"name":"edit",
            "detail":{"type":"edit","filePath":"lib.rs","unifiedDiff":"hidden diff"}}]});
        let lazy = project_stream_message(&eval, true).unwrap();
        let item = &lazy["payload"]["event"]["item"];
        assert_eq!(item["detail"]["input"], json!({"title":"Preview"}));
        assert_eq!(
            item["detail"]["output"]["content"][0]["uri"],
            "file:///preview.png"
        );
        assert_eq!(
            item["metadata"]["ompFileChanges"][0]["detail"]["filePath"],
            "lib.rs"
        );
        assert_eq!(item["metadata"]["toolDetailDeferred"], true);
        assert!(!lazy.to_string().contains("hidden"));
        for (name, detail) in [
            (
                "read",
                json!({"type":"read","filePath":"path","content":"hidden"}),
            ),
            (
                "write",
                json!({"type":"write","filePath":"path","content":"hidden"}),
            ),
            (
                "task",
                json!({"type":"sub_agent","description":"summary","log":"hidden"}),
            ),
            (
                "fetch",
                json!({"type":"fetch","url":"https://example.org","result":"hidden"}),
            ),
            (
                "search",
                json!({"type":"search","query":"cargo","filePaths":["hidden"]}),
            ),
            (
                "tool",
                json!({"type":"plain_text","label":"action","text":"hidden"}),
            ),
            (
                "tool",
                json!({"type":"unknown","input":"hidden","output":{"data":"hidden"}}),
            ),
        ] {
            let source = event(name, detail);
            let lazy = project_stream_message(&source, true).unwrap();
            assert!(!lazy.to_string().contains("hidden"), "{lazy}");
            assert_eq!(
                lazy["payload"]["event"]["item"]["metadata"]["toolDetailDeferred"],
                true
            );
        }
        for source in [
            event(
                "write",
                json!({"type":"unknown","input":{"path":"agent://child","content":"message"},"output":{"recipient":"Child"}}),
            ),
            event(
                "speak",
                json!({"type":"unknown","input":"spoken","output":null}),
            ),
            event("plan", json!({"type":"plan","text":"approval"})),
            event(
                "TodoWrite",
                json!({"type":"unknown","input":{"todos":[{"content":"task"}]},"output":null}),
            ),
        ] {
            assert_eq!(
                project_stream_message(&source, true),
                stream_message(&source)
            );
        }
    }

    #[test]
    fn stream_message_preserves_cursor_bytes_and_projects_private_event_fields() {
        let output = json!({
            "type":"agent_stream","agentId":"a","seq":17,"epoch":"epoch",
            "timestamp":"2026-01-01T00:00:00.000Z",
            "event":{"type":"timeline","provider":"omp","turnId":"turn","internal":true,
                "item":{"type":"assistant_message","text":"hello"}}
        });
        let actual = stream_message(&output).unwrap();
        let expected = json!({"type":"agent_stream","payload":{
            "agentId":"a","event":{"type":"timeline","provider":"omp",
                "item":{"type":"assistant_message","text":"hello"},"turnId":"turn"},
            "timestamp":"2026-01-01T00:00:00.000Z","seq":17,"epoch":"epoch"
        }});
        assert_eq!(
            serde_json::to_string(&actual).unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
        let thread = stream_message(&json!({
            "agentId":"a","event":{"type":"thread_started","provider":"omp","sessionId":"s"}
        }))
        .unwrap();
        let timestamp = thread["payload"]["timestamp"].as_str().unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(timestamp).is_ok());
        assert!(thread["payload"].get("seq").is_none());
        assert!(stream_message(&json!({"event":{"type":"runtime_info"}})).is_none());
    }
}
