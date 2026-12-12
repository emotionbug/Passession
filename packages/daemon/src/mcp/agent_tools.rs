use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::state::AppState;

mod model_catalog;

const DISPATCH_ACKNOWLEDGED: &str = "Dispatch acknowledged. Observe completion using get_agent_status/get_agent_activity or SDK/RPC subscriptions and wait APIs.";

pub(crate) fn definitions(agent_scope: bool) -> Vec<Value> {
    let features = json!({"type":"object","additionalProperties":true,"description":"Provider-specific feature values, for example { fast_mode: true } for Codex."});
    let create_settings = json!({"type":"object","properties":{
        "modeId":{"type":"string","description":"Session mode to configure before the first run."},
        "thinkingOptionId":{"type":"string","description":"Thinking option ID."},
        "features":features
    },"additionalProperties":false,"description":"Initial runtime settings for the new agent."});
    let update_settings = json!({"type":"object","properties":{
        "modeId":{"type":"string","description":"Session mode ID."},
        "model":{"type":["string","null"],"description":"Model ID. Pass null to clear."},
        "thinkingOptionId":{"type":["string","null"],"description":"Thinking option ID. Pass null to clear."},
        "features":features
    },"additionalProperties":false,"description":"Runtime settings to apply to the agent."});
    let id = json!({"agentId":{"type":"string","description":"ID of an agent on this daemon."}});
    let finish_description = if agent_scope {
        "Report completion, failure, or a pending permission request to this session. Defaults to true; set false to check results explicitly."
    } else {
        "Ignored for human/unbound calls; there is no completion callback."
    };
    let mut tools = vec![
        definition(
            "create_agent",
            if agent_scope {
                "Create remote agent"
            } else {
                "Create agent"
            },
            if agent_scope {
                "Start a new child session on a connected daemon and dispatch its initial prompt. Returns serverId and agentId for follow-up calls without waiting for completion. To continue a session instead, use send_remote_agent_prompt."
            } else {
                "Create an agent in an existing directory on the destination host. Requires provider/model and an initial prompt."
            },
            json!({
                "title":{"type":"string","x-trim":true,"minLength":1,"maxLength":60,"description":"Short descriptive title (<= 60 chars) summarizing the agent's focus."},
                "provider":{"type":"string","x-trim":true,"description":if agent_scope { "Copy models[].providerModel unchanged from list_remote_models on the same serverId." } else { "Required provider/model pair, for example codex/gpt-5.4." }},
                "labels":{"type":"object","additionalProperties":{"type":"string"},"description":"Labels to set on the agent"},
                "settings":create_settings,
                "initialPrompt":{"type":"string","x-trim":true,"minLength":1,"description":"Required first task to run immediately after creation."},
                "cwd":{"type":"string","minLength":1,"description":"Existing directory on the destination host. Use a path on that host, not the caller's directory."},
                "notifyOnFinish":{"type":"boolean","default":agent_scope,"description":finish_description}
            }),
            &["title", "provider", "initialPrompt", "cwd"],
        ),
        definition(
            "send_agent_prompt",
            if agent_scope {
                "Send remote agent prompt"
            } else {
                "Send agent prompt"
            },
            if agent_scope {
                "Continue a session on a connected daemon without changing its parent. Use the serverId and an agents[].id from list_remote_agents. Returns a dispatch receipt, not the task result."
            } else {
                "Send a prompt to an agent on the destination host. Returns a dispatch receipt without waiting for completion."
            },
            json!({
                "agentId":{"type":"string"}, "prompt":{"type":"string"},
                "sessionMode":{"type":"string","description":"Optional mode to set before running the prompt."},
                "activeTurnBehavior":{"type":"string","enum":["interrupt","steer"],"description":"How to send into a running turn: \"steer\" joins it, falling back to interrupt when unavailable; \"interrupt\" replaces it. Defaults to steer for agent callers and interrupt otherwise."},
                "notifyOnFinish":{"type":"boolean","default":agent_scope,"description":finish_description}
            }),
            &["agentId", "prompt"],
        ),
        definition(
            "get_agent_status",
            if agent_scope {
                "Get remote agent status"
            } else {
                "Get agent status"
            },
            "Return compact lifecycle, error, and permission status without resuming the agent. Use detail for exact snapshot fields or omitted permissions.",
            crate::activity::model::status_properties(),
            &["agentId"],
        ),
        definition(
            "list_agents",
            if agent_scope {
                "List remote agents"
            } else {
                "List agents"
            },
            if agent_scope {
                "Find existing sessions on a connected daemon. Returns agents[].id, lifecycle status, and destination serverId for follow-up status, activity, or prompts. Filter by a directory on that daemon with cwd."
            } else {
                "List recent sessions on the selected daemon with their IDs, locations, and lifecycle status."
            },
            json!({
                "includeBackground":{"type":"boolean","default":false}, "includeArchived":{"type":"boolean","default":false},
                "cwd":{"type":"string"}, "sinceHours":{"type":"integer","minimum":1,"maximum":720,"default":48},
                "statuses":{"type":"array","items":{"type":"string","enum":["initializing","idle","running","error","closed"]}},
                "limit":{"type":"integer","minimum":1,"maximum":200,"default":50}
            }),
            &[],
        ),
        definition(
            "cancel_agent",
            if agent_scope {
                "Cancel local agent run"
            } else {
                "Cancel agent run"
            },
            "Interrupt the current run of an agent on this daemon without closing its session. Returns success:false when there was no running turn.",
            id.clone(),
            &["agentId"],
        ),
        definition(
            "archive_agent",
            if agent_scope {
                "Archive local agent"
            } else {
                "Archive agent"
            },
            "Archive an agent on this daemon, interrupting its current run if needed. Removes it from the active list but retains its record and history.",
            id.clone(),
            &["agentId"],
        ),
        definition(
            "kill_agent",
            if agent_scope {
                "Close local agent runtime"
            } else {
                "Kill agent"
            },
            "Close the runtime of an agent on this daemon. Keeps its record and history resumable and does not archive the session.",
            id,
            &["agentId"],
        ),
        definition(
            "update_agent",
            if agent_scope {
                "Update local agent"
            } else {
                "Update agent"
            },
            "Change the name, labels, or runtime settings of an agent on this daemon. Omit fields you do not want to change.",
            json!({
                "agentId":{"type":"string"},"name":{"type":"string"},
                "labels":{"type":"object","additionalProperties":{"type":"string"},"description":"Labels to set on the agent"},
                "settings":update_settings
            }),
            &["agentId"],
        ),
        definition(
            "get_agent_activity",
            if agent_scope {
                "Get remote agent activity"
            } else {
                "Get agent activity"
            },
            "Read a bounded timeline page without loading the provider. Follow nextCursor for older pages, or use view=failures to filter each page. Use detail for exact retained items; preserve the page's agentId and serverId on subsequent requests.",
            crate::activity::model::activity_properties(),
            &["agentId"],
        ),
        definition(
            "set_agent_mode",
            if agent_scope {
                "Set local agent session mode"
            } else {
                "Set agent session mode"
            },
            "Switch an agent on this daemon to the specified provider-specific session mode. Returns the selected mode ID.",
            json!({"agentId":{"type":"string"},"modeId":{"type":"string"}}),
            &["agentId", "modeId"],
        ),
        definition(
            "list_pending_permissions",
            if agent_scope {
                "List local pending permissions"
            } else {
                "List pending permissions"
            },
            "List pending approval requests from live sessions on this daemon. For an authorized response, use the row's agentId and request.id with respond_to_permission.",
            json!({}),
            &[],
        ),
        definition(
            "respond_to_permission",
            if agent_scope {
                "Respond to local permission"
            } else {
                "Respond to permission"
            },
            "Approve or deny a pending request on this daemon. Use agentId and request.id from list_pending_permissions; cannot respond to requests on a connected daemon.",
            json!({
                "agentId":{"type":"string"},"requestId":{"type":"string"},
                "response":{"oneOf":[
                    {"type":"object","x-strip-unknown":true,"properties":{"behavior":{"const":"allow"},"selectedActionId":{"type":"string"},"updatedInput":{"type":"object","additionalProperties":true},"updatedPermissions":{"type":"array","items":{"type":"object","additionalProperties":true}}},"required":["behavior"],"additionalProperties":false},
                    {"type":"object","x-strip-unknown":true,"properties":{"behavior":{"const":"deny"},"selectedActionId":{"type":"string"},"message":{"type":"string"},"interrupt":{"type":"boolean"}},"required":["behavior"],"additionalProperties":false}
                ]}
            }),
            &["agentId", "requestId", "response"],
        ),
    ];
    if !agent_scope {
        tools.extend(owner_catalog_definitions());
    }
    tools
}

fn owner_catalog_definitions() -> [Value; 4] {
    let inspect_settings = json!({"type":"object","properties":{
        "modeId":{"type":"string","description":"Draft session mode ID."},
        "model":{"type":"string","description":"Draft model ID."},
        "thinkingOptionId":{"type":"string","description":"Draft thinking option ID."},
        "features":{"type":"object","additionalProperties":true,"description":"Draft provider feature values."}
    },"additionalProperties":false,"description":"Draft provider settings used to compute available features."});
    [
        definition(
            "list_providers",
            "List providers",
            "List providers configured on this daemon, including availability and session modes.",
            json!({}),
            &[],
        ),
        definition(
            "list_models",
            "List models",
            "Discover selectable models for a provider on this daemon. Filter with query, use modelId for one exact model, or set details:true for a detailed page. A thinkingOptionsRef indexes thinkingOptionSets in the same result. Use nextCursor with the same provider and query; restart if the catalog changes.",
            model_catalog::properties(),
            &["provider"],
        ),
        definition(
            "list_profiles",
            "List agent profiles",
            "List saved agent profiles on this daemon, including launch settings and selection notes. These profiles do not describe other daemons.",
            json!({}),
            &[],
        ),
        definition(
            "inspect_provider",
            "Inspect provider",
            "Inspect a provider's available modes and features for draft settings and a working directory on this daemon. Use list_models for selectable models and model details.",
            json!({
                "provider":{"type":"string","x-trim":true,"minLength":1,"description":"Provider ID, optionally with a model ID (for example codex or codex/gpt-5.4)."},
                "cwd":{"type":"string","description":"Working directory used to resolve provider feature availability."},"settings":inspect_settings
            }),
            &["provider"],
        ),
    ]
}

fn definition(
    name: &str,
    title: &str,
    description: &str,
    properties: Value,
    required: &[&str],
) -> Value {
    json!({"name":name,"title":title,"description":description,"inputSchema":{
        "type":"object","properties":properties,"required":required,"additionalProperties":true
    }})
}

fn result(structured: Value) -> Value {
    json!({"content":[],"structuredContent":structured,"isError":false})
}

fn string<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("{key} is required"))
}

fn actor(caller: Option<&str>) -> Value {
    match caller {
        Some(id) => json!({"kind":"agent","agentId":id}),
        None => json!({"kind":"owner"}),
    }
}

fn provider_model(value: &str, required: bool) -> Result<(&str, Option<&str>)> {
    let value = value.trim();
    if let Some((provider, model)) = value.split_once('/') {
        let (provider, model) = (provider.trim(), model.trim());
        if !provider.is_empty() && !model.is_empty() {
            return Ok((provider, Some(model)));
        }
    } else if !required && !value.is_empty() {
        return Ok((value, None));
    }
    if required {
        bail!("provider must be provider/model, for example codex/gpt-5.4");
    }
    bail!("provider must be <provider> or <provider>/<model>")
}

pub(crate) async fn execute(
    app: &Arc<AppState>,
    caller: Option<&str>,
    name: &str,
    mut input: Value,
    cancel: CancellationToken,
    _updates: Option<mpsc::Sender<Value>>,
) -> Result<Value> {
    if cancel.is_cancelled() {
        bail!("Tool execution cancelled");
    }
    let actor = actor(caller);
    let structured = match name {
        "create_agent" => {
            prepare_create(&mut input)?;
            let input = resolve_create(app, input)?;
            let created = app.agents.create(&actor, input).await?;
            let snapshot = created
                .get("snapshot")
                .ok_or_else(|| anyhow!("Agent creation returned no snapshot"))?;
            let live = created.get("liveSnapshot").unwrap_or(snapshot);
            json!({
                "agentId":live["id"], "type":snapshot["provider"],
                "status":live["status"], "cwd":live["cwd"],
                "currentModeId":live["currentModeId"], "availableModes":live["availableModes"],
                "guidance":"Creation acknowledged. Observe completion using get_agent_status/get_agent_activity or SDK/RPC subscriptions and wait APIs."
            })
        }
        "send_agent_prompt" => {
            let id = string(&input, "agentId")?.to_owned();
            // The source tool destructures these fields; MCP passthrough keys
            // must never become additional manager authority or run options.
            retain_fields(&mut input, &["prompt", "sessionMode", "activeTurnBehavior"]);
            input["notifyOnFinish"] = json!(false);
            input["toolMessage"] = json!(true);
            if input.get("activeTurnBehavior").is_none() {
                input["activeTurnBehavior"] = json!("interrupt");
            }
            let receipt = app.agents.send(&actor, &id, input).await?;
            let snapshot = app.agents.observe_agent_snapshot(&id).await?;
            let status = snapshot
                .as_ref()
                .and_then(|value| value.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("idle");
            json!({"success":true,"disposition":receipt["disposition"],"status":status,"guidance":DISPATCH_ACKNOWLEDGED})
        }
        "get_agent_status" => {
            let id = string(&input, "agentId")?;
            let snapshot = app
                .agents
                .observe_agent_snapshot(id)
                .await?
                .ok_or_else(|| anyhow!("Agent {id} not found"))?;
            crate::activity::model::status(&snapshot, &input)?
        }
        "list_agents" => {
            retain_fields(
                &mut input,
                &[
                    "includeBackground",
                    "includeArchived",
                    "cwd",
                    "sinceHours",
                    "statuses",
                    "limit",
                ],
            );
            crate::activity::model::agent_list(app.agents.list_agents(&actor, input).await?)
        }
        "cancel_agent" => {
            let id = string(&input, "agentId")?;
            let outcome = app.agents.control(&actor, id, "cancel", json!({})).await?;
            match outcome.get("status").and_then(Value::as_str) {
                Some("settled") => json!({"success":true}),
                Some("not_running") => json!({"success":false}),
                Some("refused") => bail!(
                    "Cannot stop agent {id} because its active run cancellation was not acknowledged"
                ),
                Some(status) => bail!("Agent cancellation did not settle: {status}"),
                None => bail!("Agent cancellation returned no outcome"),
            }
        }
        "archive_agent" | "kill_agent" => {
            let id = string(&input, "agentId")?;
            app.agents
                .control(
                    &actor,
                    id,
                    if name == "kill_agent" {
                        "close"
                    } else {
                        "archive"
                    },
                    json!({}),
                )
                .await?;
            json!({"success":true})
        }
        "update_agent" => {
            let id = string(&input, "agentId")?;
            if let Some(settings) = input.get("settings") {
                for (key, action) in [
                    ("modeId", "set_mode"),
                    ("model", "set_model"),
                    ("thinkingOptionId", "set_thinking"),
                ] {
                    if let Some(value) = settings.get(key) {
                        let mut update = serde_json::Map::new();
                        update.insert(key.to_owned(), value.clone());
                        app.agents
                            .control(&actor, id, action, Value::Object(update))
                            .await?;
                    }
                }
                if let Some(features) = settings.get("features").and_then(Value::as_object) {
                    for (feature, value) in features {
                        app.agents
                            .control(
                                &actor,
                                id,
                                "set_feature",
                                json!({"featureId":feature,"value":value}),
                            )
                            .await?;
                    }
                }
            }
            let mut update = serde_json::Map::new();
            if let Some(title) = input
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                update.insert("name".to_owned(), json!(title));
            }
            if let Some(labels) = input
                .get("labels")
                .and_then(Value::as_object)
                .filter(|value| !value.is_empty())
            {
                update.insert("labels".to_owned(), Value::Object(labels.clone()));
            }
            if !update.is_empty() {
                app.agents
                    .control(&actor, id, "update", Value::Object(update))
                    .await?;
            }
            json!({"success":true})
        }
        "get_agent_activity" => {
            let id = string(&input, "agentId")?;
            let options = crate::activity::model::timeline_options(&input)?;
            let page = app.agents.observe_timeline(id, &options).await?;
            let snapshot = app
                .agents
                .observe_agent_snapshot(id)
                .await?
                .ok_or_else(|| anyhow!("Agent {id} not found"))?;
            crate::activity::model::activity(&page, &snapshot, &input)?
        }
        "set_agent_mode" => {
            let id = string(&input, "agentId")?;
            let mode = string(&input, "modeId")?;
            app.agents
                .control(&actor, id, "set_mode", json!({"modeId":mode}))
                .await?;
            json!({"success":true,"newMode":mode})
        }
        "list_pending_permissions" => {
            json!({"permissions":app.agents.pending_permissions().await?})
        }
        "respond_to_permission" => {
            let id = string(&input, "agentId")?;
            app.agents
                .control(
                    &actor,
                    id,
                    "respond_permission",
                    json!({"requestId":string(&input,"requestId")?,"response":input["response"]}),
                )
                .await?;
            json!({"success":true})
        }
        _ if caller.is_none() => return execute_owner_catalog(app, name, input, cancel).await,
        _ => bail!("Unknown agent tool: {name}"),
    };
    Ok(result(structured))
}

fn prepare_create(input: &mut Value) -> Result<()> {
    strict_keys(
        input,
        &[
            "title",
            "provider",
            "labels",
            "settings",
            "initialPrompt",
            "notifyOnFinish",
            "cwd",
        ],
    )?;
    if string(input, "cwd")?.trim().is_empty() {
        bail!("cwd must be a nonempty string");
    }
    for key in ["title", "provider", "initialPrompt"] {
        let trimmed = string(input, key)?.trim().to_owned();
        if trimmed.is_empty() {
            bail!("{key} is required");
        }
        if key == "title" && trimmed.encode_utf16().count() > 60 {
            bail!("Title must be 60 characters or fewer");
        }
        input[key] = json!(trimmed);
    }
    provider_model(string(input, "provider")?, true)?;
    input["notifyOnFinish"] = json!(false);
    input["kind"] = json!("mcp");
    input["promptFailure"] = json!("throw");
    Ok(())
}

fn resolve_create(app: &AppState, mut input: Value) -> Result<Value> {
    let cwd = super::workspace_tools::expand_path(app, string(&input, "cwd")?.trim(), None)?;
    let object = input
        .as_object_mut()
        .ok_or_else(|| anyhow!("Tool input must be an object"))?;
    object.insert("cwd".to_owned(), json!(cwd));
    if let Some(settings) = object.remove("settings") {
        for (key, target) in [
            ("modeId", "mode"),
            ("thinkingOptionId", "thinking"),
            ("features", "features"),
        ] {
            if !object.contains_key(target)
                && let Some(value) = settings.get(key)
            {
                object.insert(target.to_owned(), value.clone());
            }
        }
    }
    Ok(input)
}

fn strict_keys(value: &Value, allowed: &[&str]) -> Result<()> {
    for key in value
        .as_object()
        .ok_or_else(|| anyhow!("Expected an object"))?
        .keys()
    {
        if !allowed.contains(&key.as_str()) {
            bail!("Unrecognized argument: {key}");
        }
    }
    Ok(())
}

async fn execute_owner_catalog(
    app: &Arc<AppState>,
    name: &str,
    input: Value,
    cancel: CancellationToken,
) -> Result<Value> {
    let structured = match name {
        "list_profiles" => {
            let mut config = app.config.mutable_snapshot();
            json!({"profiles":config.get_mut("agentProfiles").map(Value::take).unwrap_or_else(|| json!([]))})
        }
        "list_providers" => {
            let entries = tokio::select! {
                _ = cancel.cancelled() => bail!("Tool execution cancelled"),
                entries = app.providers.list(None, true) => entries?,
            };
            let providers = entries
                .iter()
                .map(provider_summary)
                .collect::<Result<Vec<_>>>()?;
            json!({"providers":providers})
        }
        "list_models" => {
            let request = model_catalog::Request::parse(&input)?;
            let provider = request.provider;
            let entry = tokio::select! {
                _ = cancel.cancelled() => bail!("Tool execution cancelled"),
                entry = app.providers.catalog(provider, None, true) => entry?,
            };
            if entry.get("enabled").and_then(Value::as_bool) != Some(true) {
                bail!("Provider '{provider}' is disabled");
            }
            match entry.get("status").and_then(Value::as_str) {
                Some("ready") => {}
                Some("error") => bail!(
                    "{}",
                    entry
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("Failed to load provider '{provider}'"))
                ),
                _ => bail!("Provider '{provider}' is not available"),
            }
            request.project(&entry, &cancel)?
        }
        "inspect_provider" => {
            let (provider, model) = provider_model(string(&input, "provider")?, false)?;
            let cwd = super::workspace_tools::resolve_scoped_cwd(
                app,
                None,
                input.get("cwd").and_then(Value::as_str),
            )
            .await?;
            let entry = tokio::select! {
                _ = cancel.cancelled() => bail!("Tool execution cancelled"),
                entry = app.providers.catalog(provider, Some(&cwd), true) => entry?,
            };
            if entry.get("enabled").and_then(Value::as_bool) != Some(true) {
                bail!("Provider '{provider}' is disabled");
            }
            if entry.get("status").and_then(Value::as_str) != Some("ready") {
                bail!(
                    "{}",
                    entry
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("Provider '{provider}' is unavailable"))
                );
            }
            let settings = input.get("settings");
            let selected_model = settings
                .and_then(|value| value.get("model"))
                .and_then(Value::as_str)
                .or(model);
            let mut config = json!({"provider":provider,"cwd":cwd});
            if let Some(model) = selected_model.filter(|value| !value.is_empty()) {
                config["model"] = json!(model);
            }
            if let Some(settings) = settings {
                for (key, target) in [
                    ("modeId", "modeId"),
                    ("thinkingOptionId", "thinkingOptionId"),
                    ("features", "featureValues"),
                ] {
                    if let Some(value) = settings
                        .get(key)
                        .filter(|value| value.as_str().is_none_or(|value| !value.is_empty()))
                    {
                        config[target] = value.clone();
                    }
                }
            }
            let features = app.agents.list_draft_features(&config).await?;
            let summary = provider_summary(&entry)?;
            json!({
                "provider":provider, "label":summary["label"], "description":summary["description"],
                "enabled":summary["enabled"], "status":summary["status"], "modes":summary["modes"],
                "selectedModel":selected_model, "features":features
            })
        }
        _ => bail!("Unknown agent tool: {name}"),
    };
    Ok(result(structured))
}

fn provider_summary(entry: &Value) -> Result<Value> {
    let provider = string(entry, "provider")?;
    let status = string(entry, "status")?;
    let mut summary = json!({
        "id":provider,
        "label":entry.get("label").filter(|value| !value.is_null()).unwrap_or(&entry["provider"]),
        "description":entry.get("description").and_then(Value::as_str).unwrap_or(""),
        "enabled":entry["enabled"],
        "modes":entry.get("modes").filter(|value| !value.is_null()).cloned().unwrap_or_else(|| json!([])),
        "status":if status == "ready" { "available" } else { status }
    });
    if let Some(error) = entry
        .get("error")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        summary["error"] = json!(error);
    }
    Ok(summary)
}

fn retain_fields(input: &mut Value, fields: &[&str]) {
    if let Some(object) = input.as_object_mut() {
        object.retain(|key, _| fields.contains(&key.as_str()));
    }
}
#[cfg(test)]
mod creation_tests {
    use super::*;

    #[test]
    fn local_provider_catalog_tools_are_owner_only() {
        let owner = definitions(false);
        let bound = definitions(true);
        for name in [
            "list_providers",
            "list_models",
            "list_profiles",
            "inspect_provider",
        ] {
            assert!(owner.iter().any(|tool| tool["name"] == name), "{name}");
            assert!(!bound.iter().any(|tool| tool["name"] == name), "{name}");
        }
    }

    #[test]
    fn bound_create_references_the_remote_model_selection() {
        let bound = definitions(true);
        let create = bound
            .iter()
            .find(|tool| tool["name"] == "create_agent")
            .unwrap();
        let provider = create["inputSchema"]["properties"]["provider"]["description"]
            .as_str()
            .unwrap();
        assert!(provider.contains("models[].providerModel"));
        assert!(provider.contains("list_remote_models"));
        assert_eq!(
            provider_model("openrouter/vendor/model", true).unwrap(),
            ("openrouter", Some("vendor/model")),
        );
    }

    fn input() -> Value {
        json!({"title":"Task","provider":"codex/model","initialPrompt":"Do the task"})
    }

    #[test]
    fn owner_creation_requires_a_destination_directory() {
        assert!(prepare_create(&mut input()).is_err());
        let mut local = input();
        local["cwd"] = json!("/existing");
        prepare_create(&mut local.clone()).unwrap();
        for key in ["workspaceId", "workspace", "relationship", "worktree"] {
            let mut retired = local.clone();
            retired[key] = json!("old");
            assert!(prepare_create(&mut retired).is_err());
        }
    }
}
