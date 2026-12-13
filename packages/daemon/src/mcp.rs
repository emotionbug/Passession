//! Agent-bound MCP authority and stateless JSON-RPC server.
mod agent_tools;
#[cfg(test)]
mod peer_tests;
mod protocol;
mod remote_tools;
mod schedule_tools;
mod workspace_tools;
pub(crate) use workspace_tools::encode_key as encode_terminal_key;

use crate::{
    providers::api::{LaunchContext, NativeToolExecutor, NativeToolInputError},
    state::AppState,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
pub use protocol::{McpHttpResponse, stdio_socket_bridge};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Weak},
};
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

/// Owner MCP can select either host. Injected tools only delegate to a peer.
const HOST_TOOLS: &[(&str, &str)] = &[
    ("create_agent", "create_remote_agent"),
    ("send_agent_prompt", "send_remote_agent_prompt"),
    ("get_agent_status", "get_remote_agent_status"),
    ("get_agent_activity", "get_remote_agent_activity"),
    ("list_agents", "list_remote_agents"),
];
struct Grant {
    agent_id: String,
    /// Provider tool policy captured when the run launched, like the source
    /// manager's per-agent policy; config edits apply on the next launch.
    policy: Option<Value>,
    cancel: CancellationToken,
}
pub struct McpService {
    app: Weak<AppState>,
    grants: RwLock<HashMap<String, Arc<Grant>>>,
}
impl McpService {
    pub fn new(app: Weak<AppState>) -> Self {
        Self {
            app,
            grants: RwLock::new(HashMap::new()),
        }
    }
    fn app(&self) -> Result<Arc<AppState>> {
        self.app
            .upgrade()
            .ok_or_else(|| anyhow!("MCP service is shut down"))
    }
    pub async fn revoke_agent(&self, agent_id: &str) {
        self.grants.write().await.retain(|_, grant| {
            if grant.agent_id == agent_id {
                grant.cancel.cancel();
                false
            } else {
                true
            }
        });
    }
    pub async fn shutdown(&self) -> Result<()> {
        for (_, grant) in self.grants.write().await.drain() {
            grant.cancel.cancel();
        }
        Ok(())
    }
    pub async fn launch_context(
        &self,
        agent_id: &str,
        config: &Value,
        env: BTreeMap<String, String>,
    ) -> Result<LaunchContext> {
        let app = self.app()?;
        let daemon = app.config.snapshot();
        let tools_enabled = injection_enabled(&daemon, config);
        let policy = if tools_enabled {
            provider_tool_policy(&daemon, config)
        } else {
            Some(json!({"enabled":false}))
        };
        // A provider policy with enabled=false withholds the runtime server and
        // native catalog entirely, as the source passes no MCP base URL.
        let enabled = tools_enabled && policy_enabled(policy.as_ref());
        let cancel = app.cancel.child_token();
        let mut servers = if config["readOnlyDebate"] == true {
            json!({})
        } else {
            strip_internal_servers(
                config
                    .get("mcpServers")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            )
        };
        let mut executor = None;
        let mut catalog = json!([]);
        // The provider-runtime manifest follows the launch and daemon switches; a
        // per-provider policy withholds the bound catalog, not the manifest.
        let manifest = if tools_enabled {
            Value::Array(
                self.definitions(None, None, true)
                    .await?
                    .into_iter()
                    .map(public_schema)
                    .collect(),
            )
        } else {
            json!([])
        };
        if enabled {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes).expect("OS randomness unavailable");
            let token = hex::encode(bytes);
            let grant = Arc::new(Grant {
                agent_id: agent_id.to_owned(),
                policy: policy.clone(),
                cancel: cancel.clone(),
            });
            let grant_guard = cancel.clone().drop_guard();
            {
                let mut grants = self.grants.write().await;
                grants.retain(|_, old| {
                    if old.agent_id == agent_id || old.cancel.is_cancelled() {
                        old.cancel.cancel();
                        false
                    } else {
                        true
                    }
                });
                grants.insert(token.clone(), grant);
            }
            catalog = self.agent_catalog(agent_id, policy.as_ref()).await?;
            if !servers.as_object().is_some_and(|s| s.contains_key("psess")) {
                if let Some(endpoint) = app.transport.local_http_endpoint() {
                    let mut url =
                        url::Url::parse(&format!("{}/mcp/agents", endpoint.trim_end_matches('/')))?;
                    url.query_pairs_mut().append_pair("callerAgentId", agent_id);
                    servers["psess"] = json!({"type":"http","url":url.as_str(),"headers":{"Authorization":format!("Bearer {token}")}});
                } else {
                    tracing::warn!(%agent_id, "Agent MCP HTTP endpoint is not bound; skipping HTTP tool injection");
                }
            }
            executor = Some(Arc::new(BoundExecutor {
                app: self.app.clone(),
                token,
            }) as Arc<dyn NativeToolExecutor>);
            if cancel.is_cancelled() {
                return Err(anyhow!("Agent MCP launch was revoked"));
            }
            grant_guard.disarm();
        } else {
            self.revoke_agent(agent_id).await;
        }
        Ok(LaunchContext {
            agent_id: agent_id.into(),
            home: app.home.clone(),
            executable: app.executable.clone(),
            env,
            mcp_servers: servers,
            tool_catalog: catalog,
            tool_manifest: manifest,
            tool_executor: executor,
            cancel,
        })
    }
    /// Preview the configured catalog without issuing or replacing the live agent's grant.
    pub(crate) async fn inspector_catalog(
        &self,
        id: &str,
        daemon: &Value,
        config: &Value,
    ) -> Result<Value> {
        let policy = provider_tool_policy(daemon, config);
        if !injection_enabled(daemon, config) || !policy_enabled(policy.as_ref()) {
            return Ok(json!([]));
        }
        self.agent_catalog(id, policy.as_ref()).await
    }

    async fn agent_catalog(&self, id: &str, policy: Option<&Value>) -> Result<Value> {
        Ok(Value::Array(
            self.definitions(Some(id), policy, false)
                .await?
                .into_iter()
                .map(public_schema)
                .collect(),
        ))
    }

    async fn definitions(
        &self,
        caller: Option<&str>,
        policy: Option<&Value>,
        manifest: bool,
    ) -> Result<Vec<Value>> {
        let agent_scope = caller.is_some() || manifest;
        let mut tools = vec![
            json!({"name":"list_hosts","title":"List registered daemons","description":"List this daemon and its registered peers, including each peer's last reported os (null if unknown). Use an online hosts[].serverId, not registrationId, for session or terminal tools.","inputSchema":{"type":"object","properties":{},"additionalProperties":false}}),
        ];
        tools.extend(workspace_tools::definitions());
        tools.extend(agent_tools::definitions(agent_scope));
        tools.extend(schedule_tools::definitions(agent_scope));
        if agent_scope {
            tools.push(remote_tools::model_definition());
        }
        tools.retain_mut(|tool| {
            let name = tool["name"].as_str().unwrap();
            // Existing disabledTools must not silently authorize the renamed operation.
            if !manifest && !tool_enabled(policy, name) {
                return false;
            }
            // Consolidating discovery and adding one-shot execution must not reopen
            // capabilities explicitly disabled for the existing provider.
            if !manifest && ((name == "list_remote_models"
                && ["list_models", "list_providers", "inspect_provider"].iter().any(|n| !tool_enabled(policy, n)))
                || (name == "run_remote_command" && !tool_enabled(policy, "send_terminal_keys"))) {
                return false;
            }
            if agent_scope && name == "list_hosts" {
                tool["name"] = json!("list_connected_daemons");
                tool["title"] = json!("List connected daemons");
                tool["description"] = json!("List registered peer daemons. Select an online hosts[].serverId, not registrationId or self.serverId. hosts[].os is the peer's last reported operating system (e.g. linux, macos, windows); null means unknown. Use it to choose destination shell syntax and paths. Use list_remote_agents for sessions, list_remote_models before create_remote_agent, or run_remote_command for a one-shot script. Local delegation uses the provider's own tools.");
                return manifest || tool_enabled(policy, "list_connected_daemons");
            }
            if let Some(&(_, peer)) = HOST_TOOLS.iter().find(|&&(owner, _)| owner == name) {
                let description = if agent_scope {
                    if !manifest && !tool_enabled(policy, peer) {
                        return false;
                    }
                    tool["name"] = json!(peer);
                    tool["inputSchema"]["required"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!("serverId"));
                    "Required destination: use the peer's serverId from list_connected_daemons. Never use self.serverId."
                } else {
                    "Destination server ID from list_hosts; omit for this host."
                };
                tool["inputSchema"]["properties"]["serverId"] = json!({"type":"string","minLength":1,"description":description});
            }
            true
        });
        Ok(tools)
    }
    async fn execute_grant(
        &self,
        token: &str,
        name: &str,
        input: Value,
        cancel: CancellationToken,
        updates: Option<mpsc::Sender<Value>>,
    ) -> Result<Value> {
        let grant = self
            .grants
            .read()
            .await
            .get(token)
            .cloned()
            .ok_or_else(|| input_error("Agent MCP capability has been revoked"))?;
        if grant.cancel.is_cancelled() {
            return Err(input_error("Agent MCP capability has been revoked"));
        }
        let operation = grant.cancel.child_token();
        let _operation_guard = operation.clone().drop_guard();
        let watcher = operation.clone();
        let task = tokio::spawn(async move {
            tokio::select! {_ = cancel.cancelled()=>watcher.cancel(),_ = watcher.cancelled()=>{}}
        });
        let result = self
            .execute_bound(
                Some(&grant.agent_id),
                grant.policy.as_ref(),
                name,
                input,
                operation.clone(),
                updates,
            )
            .await;
        operation.cancel();
        task.abort();
        result
    }
    async fn execute_bound(
        &self,
        caller: Option<&str>,
        policy: Option<&Value>,
        name: &str,
        mut input: Value,
        cancel: CancellationToken,
        updates: Option<mpsc::Sender<Value>>,
    ) -> Result<Value> {
        let app = self.app()?;
        let definition = self
            .definitions(caller, policy, false)
            .await?
            .into_iter()
            .find(|d| d["name"] == name)
            .ok_or_else(|| input_error(format!("PSESS tool not found: {name}")))?;
        if input.get("serverId").is_some()
            && definition["inputSchema"]["properties"]
                .get("serverId")
                .is_none()
        {
            return Err(input_error(format!(
                "{name} does not accept serverId; it cannot target another daemon"
            )));
        }
        validate_input(&definition["inputSchema"], &mut input)?;
        if cancel.is_cancelled() {
            return Err(anyhow!("Tool execution cancelled"));
        }
        let result = if matches!(name, "list_hosts" | "list_connected_daemons") {
            json!({"content": [], "structuredContent": app.transport.hosts.list().await?})
        } else if matches!(name, "list_remote_models" | "run_remote_command")
            || (workspace_tools::is_terminal(name) && input.get("serverId").is_some())
        {
            let origin = remote_tools::server_identity(&app)?;
            remote_tools::execute(&app, caller, &origin, name, input, cancel).await?
        } else if let Some(&(operation, _)) = HOST_TOOLS
            .iter()
            .find(|&&(owner, peer)| name == if caller.is_some() { peer } else { owner })
        {
            let server_id = remote_tools::server_identity(&app)?;
            let destination = input.get("serverId").and_then(Value::as_str);
            if caller.is_some() || destination.is_some_and(|id| id != server_id) {
                remote_tools::execute(&app, caller, &server_id, operation, input, cancel).await?
            } else {
                if let Some(object) = input.as_object_mut() {
                    object.remove("serverId");
                }
                match execute_local(&app, None, operation, input, cancel, updates).await {
                    Ok(result) => with_server_id(result, &server_id),
                    Err(error) => remote_tools::failure(&server_id, &error),
                }
            }
        } else {
            execute_local(&app, caller, name, input, cancel, updates).await?
        };
        Ok(model_visible(result))
    }
}
async fn execute_local(
    app: &Arc<AppState>,
    caller: Option<&str>,
    name: &str,
    input: Value,
    cancel: CancellationToken,
    updates: Option<mpsc::Sender<Value>>,
) -> Result<Value> {
    if name.contains("schedule") || name.ends_with("heartbeat") {
        schedule_tools::execute(app, caller, name, input).await
    } else if workspace_tools::is_terminal(name) {
        workspace_tools::execute(app, caller, name, input, cancel, updates).await
    } else {
        agent_tools::execute(app, caller, name, input, cancel, updates).await
    }
}
/// Mirrors `{...response.structuredContent, serverId: destination}`.
fn with_server_id(mut result: Value, server_id: &str) -> Value {
    if !result["structuredContent"].is_object() {
        result["structuredContent"] = json!({});
    }
    result["structuredContent"]["serverId"] = json!(server_id);
    result
}
struct BoundExecutor {
    app: Weak<AppState>,
    token: String,
}
#[async_trait]
impl NativeToolExecutor for BoundExecutor {
    async fn execute_streaming(
        &self,
        name: &str,
        input: Value,
        cancel: CancellationToken,
        updates: Option<mpsc::Sender<Value>>,
    ) -> Result<Value> {
        let app = self
            .app
            .upgrade()
            .ok_or_else(|| anyhow!("MCP tool owner closed"))?;
        app.mcp
            .execute_grant(&self.token, name, input, cancel, updates)
            .await
    }
}
pub(crate) fn input_error(message: impl Into<String>) -> anyhow::Error {
    NativeToolInputError {
        status: 400,
        issues: None,
        message: message.into(),
    }
    .into()
}
fn injection_enabled(daemon: &Value, config: &Value) -> bool {
    // Provider filesystem restrictions do not cover host-side MCP actions.
    config["readOnlyDebate"] != true
        && daemon["mcpEnabled"] != false
        && daemon["mcpInjectIntoAgents"] != false
}
/// `providers[provider].paseoTools`, the source `resolvePsessToolPolicy` lookup.
fn provider_tool_policy(daemon: &Value, config: &Value) -> Option<Value> {
    let provider = config.get("provider").and_then(Value::as_str)?;
    daemon
        .get("providerOverrides")?
        .get(provider)?
        .get("paseoTools")
        .cloned()
}
fn policy_enabled(policy: Option<&Value>) -> bool {
    !policy.is_some_and(|p| p["enabled"] == false)
}
fn tool_enabled(policy: Option<&Value>, name: &str) -> bool {
    name == "speak"
        || (policy_enabled(policy)
            && !policy
                .and_then(|p| p["disabledTools"].as_array())
                .is_some_and(|list| list.iter().any(|n| n == name)))
}
/// Drop only the daemon-owned runtime server, preserving an explicitly configured
/// third-party server also named psess. Tokens never flow into stored config.
pub fn strip_internal_servers(mut servers: Value) -> Value {
    let Some(entries) = servers.as_object_mut() else {
        return json!({});
    };
    // Old snapshots may still contain a per-run token under the former name.
    for key in ["psess", "paseo"] {
        if entries.get(key).is_some_and(|s| {
            matches!(s["type"].as_str(), Some("http" | "sse"))
                && s["url"]
                    .as_str()
                    .and_then(|u| url::Url::parse(u).ok())
                    .is_some_and(|u| u.path() == "/mcp/agents")
        }) {
            entries.remove(key);
        }
    }
    servers
}
fn normalize_input(schema: &Value, input: &mut Value) {
    if schema["x-trim"] == true
        && let Some(s) = input.as_str()
    {
        *input = json!(s.trim());
    }
    if let (Some(props), Some(obj)) = (schema["properties"].as_object(), input.as_object_mut()) {
        if schema["x-strip-unknown"] == true {
            obj.retain(|key, _| props.contains_key(key));
        }
        for (key, prop) in props {
            if !obj.contains_key(key)
                && let Some(default) = prop.get("default")
            {
                obj.insert(key.clone(), default.clone());
            }
            if let Some(v) = obj.get_mut(key) {
                normalize_input(prop, v);
            }
        }
    }
    if let Some(values) = input.as_array_mut()
        && let Some(items) = schema.get("items")
    {
        for value in values {
            normalize_input(items, value);
        }
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(variants) = schema[key].as_array() {
            for variant in variants {
                if let Some(properties) = variant["properties"].as_object() {
                    let discriminators: Vec<_> = properties
                        .iter()
                        .filter_map(|(key, schema)| schema.get("const").map(|value| (key, value)))
                        .collect();
                    if !discriminators.is_empty()
                        && discriminators
                            .iter()
                            .all(|(key, value)| input.get(key.as_str()) == Some(*value))
                    {
                        normalize_input(variant, input);
                        break;
                    }
                }
            }
        }
    }
}
fn validate_input(schema: &Value, input: &mut Value) -> Result<()> {
    normalize_input(schema, input);
    let validator = jsonschema::validator_for(schema).map_err(|e| NativeToolInputError {
        status: 500,
        issues: None,
        message: format!("Invalid tool schema: {e}"),
    })?;
    let issues:Vec<Value>=validator.iter_errors(input).map(|error|json!({"code":"invalid_value","path":error.instance_path().to_string().split('/').skip(1).map(|v|v.replace("~1","/").replace("~0","~")).collect::<Vec<_>>(),"message":error.to_string()})).collect();
    if !issues.is_empty() {
        return Err(NativeToolInputError {
            status: 400,
            message: serde_json::to_string_pretty(&issues)?,
            issues: Some(json!(issues)),
        }
        .into());
    }
    Ok(())
}
fn public_schema(mut value: Value) -> Value {
    fn strip(v: &mut Value) {
        match v {
            Value::Object(o) => {
                o.remove("x-trim");
                o.remove("x-strip-unknown");
                for value in o.values_mut() {
                    strip(value);
                }
            }
            Value::Array(a) => {
                for value in a {
                    strip(value);
                }
            }
            _ => {}
        }
    }
    strip(&mut value);
    value
}
fn model_visible(mut result: Value) -> Value {
    if result.get("structuredContent").is_none()
        || result["content"].as_array().is_some_and(|a| !a.is_empty())
    {
        return result;
    }
    let text = result["structuredContent"].to_string();
    result["content"] = json!([{"type":"text","text":text}]);
    result
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn policy_never_reintroduces_disabled_tool() {
        assert!(!tool_enabled(
            Some(&json!({"enabled":false})),
            "create_agent"
        ));
        assert!(tool_enabled(
            Some(&json!({"enabled":false,"disabledTools":["speak"]})),
            "speak"
        ));
        assert!(!tool_enabled(
            Some(&json!({"disabledTools":["create_agent"]})),
            "create_agent"
        ));
    }
    #[test]
    fn runtime_server_is_removed_without_losing_custom_servers() {
        let s = strip_internal_servers(
            json!({"psess":{"type":"http","url":"http://localhost:123/mcp/agents?callerAgentId=x","headers":{"Authorization":"Bearer secret"}},"other":{"type":"stdio","command":"example"}}),
        );
        assert!(s.get("psess").is_none());
        assert_eq!(s["other"]["command"], "example");
        let custom = json!({"psess":{"type":"http","url":"https://example.org/mcp"}});
        assert_eq!(strip_internal_servers(custom.clone()), custom);
        let restored = strip_internal_servers(json!({
            "paseo":{"type":"http","url":"http://localhost:123/mcp/agents?callerAgentId=x","headers":{"Authorization":"Bearer old"}},
            "psess":{"type":"stdio","command":"custom"}
        }));
        assert_eq!(
            restored,
            json!({"psess":{"type":"stdio","command":"custom"}})
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_listener_preserves_native_tools_and_custom_mcp_servers() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("daemon.sock");
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            root.path().join("psess"),
        );
        app.config
            .initialize_with_overrides(&json!({
                "listen":socket, "relayEnabled":false,
                "mcpEnabled":true, "mcpInjectIntoAgents":true,
            }))
            .await
            .unwrap();
        app.transport.initialize().await.unwrap();
        assert_eq!(app.transport.listen_string().as_deref(), socket.to_str());
        let launch = app
            .mcp
            .launch_context(
                "test-agent",
                &json!({"mcpServers":{"custom":{"type":"stdio","command":"example"}}}),
                BTreeMap::new(),
            )
            .await
            .unwrap();

        assert_eq!(launch.mcp_servers["custom"]["command"], "example");
        assert!(launch.mcp_servers.get("psess").is_none());
        let tools = launch.tool_executor.unwrap();
        let directory = tools
            .execute(
                "list_connected_daemons",
                json!({}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            directory["structuredContent"]["self"]["os"],
            std::env::consts::OS
        );
        app.transport.shutdown().await.unwrap();
    }

    #[test]
    fn input_errors_preserve_status_and_issues() {
        let mut input = json!({"n":"wrong"});
        let error = validate_input(
            &json!({"type":"object","properties":{"n":{"type":"integer"}}}),
            &mut input,
        )
        .unwrap_err();
        let error = error.downcast_ref::<NativeToolInputError>().unwrap();
        assert_eq!(error.status, 400);
        assert_eq!(error.issues.as_ref().unwrap()[0]["path"], json!(["n"]));
    }
    #[test]
    fn model_content_preserves_structured_values_and_existing_errors() {
        let structured = json!({"entries":[{"errorText":"failure\nwith details"}],
            "nextCursor":{"epoch":"e","maxSeq":4,"beforeSeq":2}});
        let result = model_visible(json!({"content":[],"structuredContent":structured}));
        let decoded: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(decoded, structured);
        assert_eq!(result["structuredContent"], structured);
        let error = json!({"isError":true,"content":[{"type":"text","text":"permission denied"}],
            "structuredContent":{"code":"denied"}});
        assert_eq!(model_visible(error.clone()), error);
    }
    #[test]
    fn provider_policy_comes_from_provider_overrides() {
        let daemon =
            json!({"providerOverrides":{"codex":{"paseoTools":{"disabledTools":["kill_agent"]}}}});
        let policy = provider_tool_policy(&daemon, &json!({"provider":"codex"}));
        assert!(!tool_enabled(policy.as_ref(), "kill_agent"));
        assert!(tool_enabled(policy.as_ref(), "list_agents"));
        assert!(provider_tool_policy(&daemon, &json!({"provider":"claude"})).is_none());
        assert!(!policy_enabled(Some(&json!({"enabled":false}))));
        assert!(policy_enabled(None));
    }
    #[tokio::test]
    async fn host_tools_advertise_server_selector_and_policy_filters_catalog() {
        let service = McpService::new(Weak::new());
        let tools = service.definitions(None, None, false).await.unwrap();
        for tool in &tools {
            let name = tool["name"].as_str().unwrap();
            assert_eq!(
                tool["inputSchema"]["properties"].get("serverId").is_some(),
                HOST_TOOLS.iter().any(|&(owner, _)| owner == name)
                    || workspace_tools::is_terminal(name)
                    || name == "run_remote_command",
                "{name}"
            );
        }
        let policy = json!({"disabledTools":["archive_agent"]});
        let filtered = service
            .definitions(None, Some(&policy), false)
            .await
            .unwrap();
        assert!(!filtered.iter().any(|tool| tool["name"] == "archive_agent"));
        assert!(filtered.iter().any(|tool| tool["name"] == "create_agent"));
        for disabled in ["create_agent", "create_remote_agent"] {
            let filtered = service
                .definitions(
                    Some("parent"),
                    Some(&json!({"disabledTools":[disabled]})),
                    false,
                )
                .await
                .unwrap();
            assert!(
                !filtered
                    .iter()
                    .any(|tool| tool["name"] == "create_remote_agent")
            );
        }
    }

    #[tokio::test]
    async fn provider_setup_is_not_an_mcp_tool_for_any_scope() {
        let service = McpService::new(Weak::new());
        for caller in [None, Some("bound-agent")] {
            let tools = service.definitions(caller, None, false).await.unwrap();
            assert!(tools.iter().all(|tool| {
                !matches!(
                    tool["name"].as_str(),
                    Some("provider_setup" | "provider_setup_request" | "setup_provider")
                )
            }));
        }
    }

    #[test]
    fn local_host_results_echo_destination() {
        let result = with_server_id(
            json!({"content":[],"structuredContent":{"agentId":"a"},"isError":false}),
            "srv_local",
        );
        assert_eq!(
            result["structuredContent"],
            json!({"agentId":"a","serverId":"srv_local"})
        );
    }
}
