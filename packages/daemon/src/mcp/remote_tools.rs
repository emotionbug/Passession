use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{state::AppState, transport::hosts::HostClient};
use psess_client::transport::HostError;

#[path = "remote_models.rs"]
mod remote_models;
pub(super) use remote_models::model_definition;
#[path = "remote_terminals.rs"]
mod remote_terminals;

pub(super) fn server_identity(app: &AppState) -> Result<String> {
    app.transport
        .identity()
        .get("serverId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("Daemon server identity is not initialized"))
}

pub(super) async fn execute(
    app: &Arc<AppState>,
    caller: Option<&str>,
    origin: &str,
    name: &str,
    input: Value,
    cancel: CancellationToken,
) -> Result<Value> {
    if let Some(caller) = caller
        && matches!(name, "create_agent" | "send_agent_prompt")
    {
        if cancel.is_cancelled() {
            bail!("Tool execution cancelled");
        }
        // Peer admission survives a closed tool call. Keep its owner alive to
        // retire a child acknowledged after Stop instead of orphaning it.
        let run = app.agents.notifications.delegation_id(caller).await;
        let app = app.clone();
        let caller = caller.to_owned();
        let origin = origin.to_owned();
        let name = name.to_owned();
        return tokio::spawn(async move {
            execute_owned(
                &app,
                Some(&caller),
                &origin,
                &name,
                input,
                app.cancel.child_token(),
                Some(&run),
            )
            .await
        })
        .await?;
    }
    execute_owned(app, caller, origin, name, input, cancel, None).await
}

struct Submission<'a> {
    app: &'a Arc<AppState>,
    run: Option<&'a str>,
    registration: Option<crate::agent::notifications::FinishRegistration>,
    submitted: bool,
    delegated: bool,
}

async fn execute_owned(
    app: &Arc<AppState>,
    caller: Option<&str>,
    origin: &str,
    name: &str,
    input: Value,
    cancel: CancellationToken,
    run: Option<&str>,
) -> Result<Value> {
    let destination = required(&input, "serverId")?;
    if destination == origin {
        return Err(super::input_error(
            "Use a registered peer's hosts[].serverId, not self.serverId. This request was not executed locally.",
        ));
    }
    if name == "run_remote_command" {
        if ["uploads", "command", "downloads"]
            .iter()
            .all(|key| input.get(*key).is_none())
        {
            return Err(super::input_error("Supply uploads, command, or downloads"));
        }
        if input["command"]
            .as_str()
            .is_some_and(|s| s.len() > 32768 || s.contains('\0'))
        {
            return Err(super::input_error(
                "command must be at most 32 KiB UTF-8 without NUL",
            ));
        }
    }
    let notify = caller.is_some() && input.get("notifyOnFinish") != Some(&Value::Bool(false));
    let mut submission = Submission {
        app,
        run,
        registration: None,
        submitted: false,
        delegated: false,
    };
    let operation = async {
        let client = app.transport.hosts.tool_client(destination, cancel).await?;
        let operation = {
            let request = execute_remote(&client, caller, origin, name, &input, &mut submission);
            tokio::pin!(request);
            loop {
                tokio::select! {
                    biased;
                    result = &mut request => break result,
                    event = client.next_event() => {
                        // This one-shot client owns no persistent observations, but
                        // must consume unsolicited frames while creation is running.
                        if let Err(error) = event { break Err(error); }
                    }
                }
            }
        };
        let closed = client.close().await;
        match operation {
            Err(error) => Err(error),
            Ok(value) => closed.map(|()| value),
        }
    }
    .await;
    let definite_failure = operation
        .as_ref()
        .err()
        .is_some_and(|error| !submission.submitted || error.downcast_ref::<HostError>().is_some());
    if !definite_failure
        && submission.delegated
        && let (Some(caller), Some(run)) = (caller, run)
    {
        let child = if name == "create_agent" {
            required(
                operation.as_ref().expect("creation returned an agent"),
                "agentId",
            )?
        } else {
            required(&input, "agentId")?
        };
        if !app
            .agents
            .notifications
            .track_remote(caller, destination, child, run)
            .await
        {
            if let Some(registration) = submission.registration {
                registration.reject().await?;
            }
            app.agents
                .stop_remote_delegation(caller, destination, child, run)
                .await?;
            return Ok(failure(destination, &anyhow!("Delegation interrupted")));
        }
    }
    if let Some(registration) = submission.registration {
        let settled = if definite_failure {
            registration.reject().await
        } else {
            registration.accept().await
        };
        if let Err(error) = settled {
            return Ok(failure(destination, &error));
        }
    }
    match operation {
        Ok(mut structured) => {
            if name == "create_agent" && notify {
                let child = required(&structured, "agentId")?;
                let registered = app
                    .agents
                    .register_finish_subscription(
                        json!({
                            "callerAgentId": caller,
                            "childAgentId": child,
                            "serverId": destination,
                            "requireParentOwnership": true,
                            "delegationId": run,
                        }),
                        false,
                    )
                    .await;
                if let Err(error) = registered {
                    return Ok(failure(
                        destination,
                        &anyhow!(
                            "Remote child {child} was created, but its completion notification could not be registered: {error}. Inspect this child instead of creating another."
                        ),
                    ));
                }
                structured["guidance"] = json!(
                    "Remote child created. Keep the returned serverId and agentId for follow-ups. Its completion or permission request will be reported here; do not poll."
                );
            } else if name == "create_agent" && caller.is_some() {
                structured["guidance"] = json!(
                    "Completion notifications are off. Keep serverId and agentId for get_remote_agent_status or get_remote_agent_activity."
                );
            }
            structured
                .as_object_mut()
                .ok_or_else(|| anyhow!("Remote tool result is not an object"))?
                .insert("serverId".into(), json!(destination));
            Ok(result(structured))
        }
        Err(error) => Ok(failure(destination, &error)),
    }
}

fn result(structured: Value) -> Value {
    json!({"content": [], "structuredContent": structured})
}

pub(super) fn failure(server_id: &str, error: &anyhow::Error) -> Value {
    let mut structured = json!({"serverId": server_id, "error": error.to_string()});
    if let Some(partial) = error.downcast_ref::<remote_terminals::PartialRun>() {
        structured["completed"] = partial.completed.clone();
    }
    if let Some(error) = error.chain().find_map(|e| e.downcast_ref::<HostError>()) {
        structured["code"] = json!(error.code);
    }
    json!({"isError": true, "content": [{"type": "text", "text": structured.to_string()}], "structuredContent": structured})
}

fn required<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| super::input_error(format!("{key} is required")))
}

fn copy_fields(target: &mut Value, source: &Value, fields: &[(&str, &str)]) {
    for (from, to) in fields {
        if let Some(value) = source.get(*from) {
            target[*to] = value.clone();
        }
    }
}

fn require_feature(client: &HostClient, feature: &str, message: &str) -> Result<()> {
    if client.features().get(feature) != Some(&Value::Bool(true)) {
        bail!("{message}");
    }
    Ok(())
}

async fn request(client: &HostClient, message: Value, response_type: &str) -> Result<Value> {
    let mut response = client.request(message, response_type).await?;
    response
        .as_object_mut()
        .and_then(|response| response.remove("payload"))
        .filter(Value::is_object)
        .ok_or_else(|| anyhow!("Invalid {response_type} payload"))
}

fn payload_error(payload: &Value) -> Result<()> {
    if let Some(error) = payload
        .get("error")
        .and_then(Value::as_str)
        .filter(|error| !error.is_empty())
    {
        bail!("{error}");
    }
    Ok(())
}

async fn fetch_agent(client: &HostClient, agent_id: &str) -> Result<Value> {
    let mut response = request(
        client,
        json!({"type":"fetch_agent_request", "agentId":agent_id}),
        "fetch_agent_response",
    )
    .await?;
    payload_error(&response)?;
    response
        .as_object_mut()
        .and_then(|response| response.remove("agent"))
        .filter(Value::is_object)
        .ok_or_else(|| anyhow!("Agent {agent_id} not found"))
}

fn entries(mut payload: Value) -> Result<Vec<Value>> {
    payload_error(&payload)?;
    match payload
        .as_object_mut()
        .and_then(|payload| payload.remove("entries"))
    {
        Some(Value::Array(entries)) => Ok(entries),
        _ => bail!("Remote response has no entries array"),
    }
}

async fn execute_remote(
    client: &HostClient,
    caller: Option<&str>,
    origin: &str,
    name: &str,
    input: &Value,
    submission: &mut Submission<'_>,
) -> Result<Value> {
    match name {
        "list_remote_models" => remote_models::list(client, input).await,
        "run_remote_command" => {
            remote_terminals::run_command(submission.app, caller, client, input).await
        }
        n if super::workspace_tools::is_terminal(n) => {
            remote_terminals::execute(client, n, input).await
        }
        "create_agent" => {
            submission.delegated = caller.is_some();
            create_agent(client, caller, origin, input, submission.run).await
        }
        "send_agent_prompt" => {
            let agent_id = required(input, "agentId")?;
            if caller.is_none()
                && let Some(mode) = input.get("sessionMode")
            {
                let response = request(
                    client,
                    json!({"type":"set_agent_mode_request", "agentId":agent_id,"modeId":mode}),
                    "set_agent_mode_response",
                )
                .await?;
                if response.get("accepted") != Some(&Value::Bool(true)) {
                    bail!(
                        "{}",
                        response
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("setAgentMode rejected")
                    );
                }
            }
            let agent = fetch_agent(client, agent_id).await?;
            let mut message = json!({
                "type":"send_agent_message_request", "agentId":agent_id,
                "toolMessage":true,
                "text":input["prompt"], "messageId":uuid::Uuid::new_v4().to_string(),
                "activeTurnBehavior":input.get("activeTurnBehavior").cloned().unwrap_or_else(|| json!(if caller.is_some() {"steer"} else {"interrupt"})),
            });
            if let Some(caller) = caller {
                require_feature(
                    client,
                    "agentMessageProvenance",
                    "Update the PSESS host to send messages with agent provenance.",
                )?;
                require_feature(
                    client,
                    "agentMessageBatching",
                    "Update the PSESS host to send messages with a qualified agent address.",
                )?;
                message["sourceAgentId"] = json!(caller);
                message["sourceAgentServerId"] = json!(origin);
                copy_fields(&mut message, input, &[("sessionMode", "sessionMode")]);
                submission.delegated = agent["labels"]["paseo.parent-agent-id"] == caller
                    && agent["labels"]["paseo.parent-server-id"] == origin;
                if submission.delegated {
                    require_feature(
                        client,
                        "qualifiedDelegationStop",
                        "Update the host to support stopping delegated work.",
                    )?;
                    message["delegationId"] = json!(submission.run);
                }
                // Install intent before dispatch. A transport loss does not
                // establish whether the destination accepted the mutation.
                if input["notifyOnFinish"] != false {
                    submission.registration = Some(submission.app.agents.register_finish_subscription(
                        json!({
                            "callerAgentId":caller, "childAgentId":agent_id, "serverId":input["serverId"],
                            "requireParentOwnership":submission.delegated,
                            "delegationId":message["delegationId"],
                        }), true,
                    ).await?);
                }
            }
            submission.submitted = true;
            let response = request(client, message, "send_agent_message_response").await?;
            if response.get("accepted") != Some(&Value::Bool(true)) {
                submission.submitted = false;
                bail!(
                    "{}",
                    response
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("sendAgentMessage rejected")
                );
            }
            let mut receipt = json!({
                "success":true, "agentId":agent_id, "status":agent["status"],
                "guidance":if caller.is_some() && input["notifyOnFinish"] != false {
                    "Prompt accepted, not necessarily completed. Its completion or permission request will be reported here; do not poll."
                } else if caller.is_some() {
                    "Notifications are off. Use get_remote_agent_status or get_remote_agent_activity with this serverId and agentId when needed."
                } else {
                    "Prompt accepted, not necessarily completed. Check get_agent_status or get_agent_activity with this serverId and agentId."
                },
            });
            copy_fields(
                &mut receipt,
                &response,
                &[("deliveryStatus", "deliveryStatus")],
            );
            Ok(receipt)
        }
        "get_agent_status" => {
            let agent = fetch_agent(client, required(input, "agentId")?).await?;
            crate::activity::model::status(&agent, input)
        }
        "get_agent_activity" => {
            require_feature(
                client,
                "readOnlyAgentTimeline",
                "Update the destination host to read activity without starting its provider",
            )?;
            let agent_id = required(input, "agentId")?;
            let mut options = crate::activity::model::timeline_options(input)?;
            options["type"] = json!("fetch_agent_timeline_request");
            options["agentId"] = json!(agent_id);
            options["observationOnly"] = json!(true);
            let page = request(client, options, "fetch_agent_timeline_response").await?;
            payload_error(&page)?;
            let agent = fetch_agent(client, agent_id).await?;
            crate::activity::model::activity(&page, &agent, input)
        }
        "list_agents" => {
            let background = input.get("includeBackground") == Some(&Value::Bool(true));
            if background {
                require_feature(
                    client,
                    "backgroundWorkspaces",
                    "Update the host to use background workspaces.",
                )?;
            }
            let rows = entries(request(client, json!({
                "type":"fetch_agents_request", "includeBackground":background,
                "filter":{"includeArchived":input.get("includeArchived") == Some(&Value::Bool(true))},
            }), "fetch_agents_response").await?)?;
            let agents = rows
                .into_iter()
                .map(|mut row| {
                    row.as_object_mut()
                        .and_then(|row| row.remove("agent"))
                        .filter(Value::is_object)
                        .ok_or_else(|| anyhow!("Remote agent entry has no snapshot"))
                })
                .collect::<Result<Vec<_>>>()?;
            let mut options = json!({});
            copy_fields(
                &mut options,
                input,
                &[
                    ("statuses", "statuses"),
                    ("sinceHours", "sinceHours"),
                    ("limit", "limit"),
                ],
            );
            if let Some(cwd) = input
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|cwd| !cwd.is_empty())
            {
                options["cwd"] = json!(cwd);
            }
            Ok(crate::activity::model::agent_list(
                crate::agent::select_agent_list_items(agents, &options)?,
            ))
        }
        _ => Err(super::input_error(format!("Unknown remote tool: {name}"))),
    }
}

async fn create_agent(
    client: &HostClient,
    caller: Option<&str>,
    origin: &str,
    input: &Value,
    run: Option<&str>,
) -> Result<Value> {
    const ALLOWED: &[&str] = &[
        "serverId",
        "provider",
        "title",
        "initialPrompt",
        "cwd",
        "labels",
        "notifyOnFinish",
        "idempotencyKey",
        "settings",
    ];
    let object = input
        .as_object()
        .ok_or_else(|| super::input_error("Tool input must be an object"))?;
    if let Some(key) = object.keys().find(|key| !ALLOWED.contains(&key.as_str())) {
        return Err(super::input_error(format!(
            "Unrecognized remote create_agent argument: {key}"
        )));
    }
    let title = required(input, "title")?.trim();
    if title.is_empty() || title.encode_utf16().count() > 60 {
        return Err(super::input_error(
            "title must contain between 1 and 60 characters",
        ));
    }
    let provider = required(input, "provider")?.trim();
    let (provider, model) = provider
        .split_once('/')
        .map(|(provider, model)| (provider.trim(), model.trim()))
        .filter(|(provider, model)| !provider.is_empty() && !model.is_empty())
        .ok_or_else(|| {
            super::input_error("provider must be provider/model, for example codex/gpt-5.4")
        })?;
    let cwd = required(input, "cwd")?;
    let prompt = required(input, "initialPrompt")?;
    let mut labels = match input.get("labels") {
        Some(Value::Object(labels)) => Value::Object(labels.clone()),
        None => Value::Object(Map::new()),
        _ => return Err(super::input_error("labels must be a string record")),
    };
    if labels
        .as_object()
        .is_some_and(|labels| labels.values().any(|value| !value.is_string()))
    {
        return Err(super::input_error("labels must be a string record"));
    }
    if let Some(caller) = caller {
        labels["paseo.parent-agent-id"] = json!(caller);
        labels["paseo.parent-server-id"] = json!(origin);
    }
    let mut config = json!({"provider":provider,"model":model,"cwd":cwd,"title":title});
    if let Some(settings) = input.get("settings") {
        copy_fields(
            &mut config,
            settings,
            &[
                ("modeId", "modeId"),
                ("thinkingOptionId", "thinkingOptionId"),
                ("features", "featureValues"),
            ],
        );
    }
    let modern = client.features().get("creationLifecycle") == Some(&Value::Bool(true));
    let mut message = json!({
        "type":if modern {"agent.create.request"} else {"create_agent_request"},
        "config":config,"labels":labels,"initialPrompt":prompt,
    });
    if let Some(run) = run {
        require_feature(
            client,
            "qualifiedDelegationStop",
            "Update the host to support stopping delegated work.",
        )?;
        message["delegationId"] = json!(run);
    }
    if modern {
        message["idempotencyKey"] = input
            .get("idempotencyKey")
            .cloned()
            .unwrap_or_else(|| json!(uuid::Uuid::new_v4().to_string()));
    }
    // Old hosts cannot accept an idempotency key together with an initial prompt.
    // Never replay either modern or legacy creation after a lost response.
    let mut response = request(
        client,
        message,
        if modern {
            "agent.create.response"
        } else {
            "status"
        },
    )
    .await?;
    payload_error(&response)?;
    let snapshot = response
        .as_object_mut()
        .and_then(|response| response.remove("agent"))
        .filter(Value::is_object)
        .ok_or_else(|| anyhow!("Agent creation failed"))?;
    let mut summary = json!({});
    copy_fields(
        &mut summary,
        &snapshot,
        &[
            ("id", "agentId"),
            ("provider", "type"),
            ("status", "status"),
            ("cwd", "cwd"),
            ("currentModeId", "currentModeId"),
            ("availableModes", "availableModes"),
        ],
    );
    required(&summary, "agentId")?;
    Ok(summary)
}
