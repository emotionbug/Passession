mod catalog;
mod options;
mod projection;
mod prompt;
mod readiness;
mod storage;
mod tasks;
mod transport;

pub(crate) use catalog::{external_transport, model_family_label};

use super::api::{
    AgentProvider, AgentSession, EventSink, HistoryCoverage, ImportedSession, LaunchContext,
    ProviderSpec, RewindTarget, SubagentHistory, SubagentHistoryRequest, UnloadReadiness,
};
use super::mcp_elicitation::{self, Answer, Elicitation};
use crate::providers::registry::catalog::{
    memo::{self, Loaded, Memo},
    refresh_activity,
};
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use projection::Projection;
use psess_client::process::{CommandSpec, run};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use transport::{StdoutFrameError, Transport};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(60);
fn capabilities() -> Value {
    json!({"supportsStreaming":true,"supportsSessionPersistence":true,"supportsSessionListing":true,"supportsDynamicModes":true,"supportsMcpServers":true,"supportsReasoningStream":true,"supportsToolInvocations":true,"supportsRewindConversation":true,"supportsRewindFiles":true,"supportsRewindBoth":true})
}

fn runtime_failure_events(
    projection: &mut Projection,
    provider: &str,
    message: &str,
    framing_failure: bool,
) -> Vec<Value> {
    let mut events = projection.runtime_failed(message);
    if framing_failure && !events.iter().any(|event| event["type"] == "turn_failed") {
        events.push(json!({"type":"timeline","provider":provider,
            "item":{"type":"notification","level":"error","message":message}}));
    }
    events
}

fn merged_env(spec: &ProviderSpec, context: Option<&LaunchContext>) -> BTreeMap<String, String> {
    options::provider_env(spec, context.map(|context| &context.env))
}

/// Whether a held live sidechain row is already in an applied snapshot. An
/// assistant or reasoning row of a message the snapshot holds finished is a
/// chunk of text the snapshot already has. Any other row, such as a tool's
/// later status or a message still streaming, is covered only by an identical
/// row, so a newer update with the same ID is kept.
fn covered_by_snapshot(item: &Value, snapshot: &[Value], finished: &HashSet<String>) -> bool {
    let text = matches!(
        item["type"].as_str(),
        Some("assistant_message" | "reasoning")
    );
    (text
        && item["messageId"]
            .as_str()
            .is_some_and(|id| finished.contains(id)))
        || snapshot.contains(item)
}
pub struct ClaudeProvider {
    spec: ProviderSpec,
    capabilities: Value,
    sessions: Mutex<Vec<Weak<ClaudeSession>>>,
    /// The no-prompt initialize response lists both models and commands, so
    /// catalog refreshes and draft command reads share one discovery.
    initialized: Memo<Arc<Value>>,
}
impl ClaudeProvider {
    pub fn new(spec: ProviderSpec) -> Self {
        Self {
            spec,
            capabilities: capabilities(),
            sessions: Mutex::new(Vec::new()),
            initialized: Memo::default(),
        }
    }

    async fn session(
        &self,
        mut config: Value,
        context: LaunchContext,
        options: Value,
        persistence: Option<Value>,
        sink: EventSink,
    ) -> Result<Arc<ClaudeSession>> {
        if let Some(handle) = &persistence {
            let mut merged = handle["metadata"].as_object().cloned().unwrap_or_default();
            if let Some(overrides) = config.as_object() {
                merged.extend(overrides.clone());
            }
            config = Value::Object(merged);
        }
        if !config.is_object() {
            bail!("Claude session configuration must be an object");
        }
        config["provider"] = json!(self.spec.id);
        if let Some(model) = config["model"].as_str() {
            let model = model.trim().to_owned();
            if model.is_empty() {
                config.as_object_mut().unwrap().remove("model");
            } else {
                config["model"] = json!(model);
            }
        }
        if let Some(provider_options) = config.get("providerOptions") {
            options::validate_provider_options(provider_options)?;
        }
        let tools = context
            .tool_catalog
            .as_array()
            .or_else(|| context.tool_catalog["tools"].as_array());
        if tools.is_some_and(|tools| !tools.is_empty()) && context.tool_executor.is_none() {
            bail!("Claude runtime tool catalog requires a native tool executor");
        }
        let cwd = config["cwd"]
            .as_str()
            .ok_or_else(|| anyhow!("Claude requires the original working directory"))?
            .to_owned();
        let env = merged_env(&self.spec, Some(&context));
        let mode = catalog::launch_mode(&config).to_owned();
        options::validate_mode(&mode, &env)?;
        catalog::validate_thinking(
            config["model"].as_str(),
            config["thinkingOptionId"].as_str(),
        )?;
        let native_id = persistence
            .as_ref()
            .and_then(|p| p["sessionId"].as_str())
            .map(str::to_owned);
        if persistence.is_some() && native_id.is_none() {
            bail!("Cannot resume: persistence handle has no sessionId");
        }
        let mut history_events = Vec::new();
        let mut history_coverage = if native_id.is_none() {
            crate::providers::api::HistoryCoverage::Complete
        } else {
            crate::providers::api::HistoryCoverage::Unverified
        };
        let mut anchors = Vec::new();
        let mut history_skipped = false;
        // A relocated transcript can require searching every project directory.
        // Replay the path we sampled, then resolve it afresh before certification.
        let transcript = if let Some(id) = &native_id {
            storage::transcript_path(&cwd, id, &env).await.ok()
        } else {
            None
        };
        let before = if let Some(path) = &transcript {
            storage::native_revision(path).await
        } else {
            None
        };
        if options["purpose"] != "history"
            && before
                .as_ref()
                .is_some_and(|native| options["historyCheckpoint"]["native"] == *native)
            && let Ok(saved) =
                serde::Deserialize::deserialize(&options["historyCheckpoint"]["anchors"])
        {
            anchors = saved;
            history_skipped = true;
        }
        if let Some(id) = native_id.as_ref().filter(|_| !history_skipped) {
            let loaded = async {
                let path = match transcript {
                    Some(path) => path,
                    None => storage::transcript_path(&cwd, id, &env).await?,
                };
                storage::read_history(&path).await
            }
            .await;
            match loaded {
                Ok(history) => {
                    for entry in &history.parent_entries {
                        remember_anchor(&mut anchors, entry);
                    }
                    history_events = projection::project_history(&self.spec.id, &history);
                    if history.complete {
                        history_coverage = crate::providers::api::HistoryCoverage::Complete;
                        if history.subagents.is_empty()
                            && history.workflows.is_empty()
                            && before.is_some()
                            && let Ok(path) = storage::transcript_path(&cwd, id, &env).await
                            && before == storage::native_revision(&path).await
                        {
                            history_events.push(json!({"type":"history_checkpoint",
                                "revision":{"native":before,"anchors":anchors}}));
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(error=%error,"Claude persisted history could not be loaded; retaining native resume handle")
                }
            }
        }
        let features = Arc::<[Value]>::from(catalog::features(&config));
        let provider = self.spec.id.clone();
        let session = Arc::new_cyclic(|weak| ClaudeSession {
            weak: weak.clone(),
            spec: self.spec.clone(),
            context,
            sink,
            holds: Default::default(),
            capabilities: capabilities(),
            history_events: Mutex::new((history_events, history_coverage)),
            history_skipped: Mutex::new(history_skipped),
            env,
            persist: options["persistSession"].as_bool(),
            usage_key: uuid::Uuid::new_v4().to_string(),
            gate: tokio::sync::Mutex::new(()),
            state: Mutex::new(State {
                config,
                features,
                native_id,
                fresh_id: None,
                mode: mode.clone(),
                plan_resume: if mode == "plan" { None } else { Some(mode) },
                runtime: None,
                initialized: Value::Null,
                restart: false,
                closed: false,
                active_turn: None,
                active_generation: None,
                main_running: false,
                interrupt_pending: false,
                unstarted: HashSet::new(),
                permissions: HashMap::new(),
                anchors,
                projection: Projection::new(provider),
                tasks: readiness::TaskLedger::default(),
                task_controls: tasks::TaskControls::default(),
                runtime_model: None,
            }),
        });
        self.sessions.lock().unwrap().push(Arc::downgrade(&session));
        Ok(session)
    }

    fn command(&self, args: &[&str]) -> Result<CommandSpec> {
        let (program, prefix) = self
            .spec
            .command
            .split_first()
            .ok_or_else(|| anyhow!("Claude executable command is empty"))?;
        let mut argv = prefix.to_vec();
        argv.extend(args.iter().map(|v| (*v).to_owned()));
        Ok(CommandSpec {
            program: program.clone(),
            args: argv,
            cwd: None,
            env: merged_env(&self.spec, None),
            clear_env: true,
        })
    }

    async fn discover(&self, cancel: CancellationToken) -> Result<Arc<Value>> {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("Cannot resolve home directory"))?;
        let launch = options::discovery_launch(&self.spec, &home)?;
        // Discovery reads only user settings and user-level commands, skills
        // and plugins; credentials decide which models the account sees.
        let config_dir = storage::config_dir(&launch.command.env)?;
        let watched = [
            "settings.json",
            ".credentials.json",
            "commands",
            "skills",
            "plugins",
        ]
        .map(|name| config_dir.join(name));
        let fingerprint = memo::fingerprint(&watched).await;
        let key = memo::key(&json!([
            launch.command.program,
            launch.command.args,
            home.as_os_str().as_encoded_bytes(),
            memo::shared_env(&launch.command.env),
            launch.initialize,
            fingerprint
        ]));
        let waiting = cancel.clone();
        self.initialized
            .get_or_load(key, &waiting, || async move {
                let (transport, mut incoming) = Transport::spawn(launch.command, cancel).await?;
                let responder = transport.clone();
                let pump = tokio::spawn(async move {
                    while let Some(frame) = incoming.recv().await {
                        let frame = frame?;
                        if frame["type"] == "control_request" {
                            let id = frame["request_id"]
                                .as_str()
                                .ok_or_else(|| anyhow!("Claude control request has no id"))?;
                            responder
                                .reply(
                                    id,
                                    Err(anyhow!(
                                        "Model discovery does not grant tool or hook execution"
                                    )),
                                )
                                .await?;
                        }
                    }
                    Ok::<(), anyhow::Error>(())
                });
                let result = transport
                    .request(launch.initialize, Duration::from_secs(5))
                    .await;
                pump.abort();
                let _ = pump.await;
                let closed = transport.close().await;
                closed?;
                result.map(|initialized| Loaded::Complete(Arc::new(initialized)))
            })
            .await
    }
}

#[async_trait]
impl AgentProvider for ClaudeProvider {
    fn id(&self) -> &str {
        &self.spec.id
    }
    fn capabilities(&self) -> &Value {
        &self.capabilities
    }
    fn resolve_configured_model(&self, model: Value) -> Result<Value> {
        Ok(catalog::resolve_configured_model(model))
    }
    async fn resolve_catalog_modes(
        &self,
        _cancel: CancellationToken,
    ) -> Result<Option<super::manifest::CatalogModes>> {
        Ok(Some(catalog::mode_catalog(&merged_env(&self.spec, None))))
    }
    async fn create_session(
        &self,
        config: Value,
        context: LaunchContext,
        options: Value,
        sink: EventSink,
    ) -> Result<Arc<dyn AgentSession>> {
        Ok(self.session(config, context, options, None, sink).await?)
    }
    async fn resume_session(
        &self,
        persistence: Value,
        config: Value,
        context: LaunchContext,
        options: Value,
        sink: EventSink,
    ) -> Result<Arc<dyn AgentSession>> {
        Ok(self
            .session(config, context, options, Some(persistence), sink)
            .await?)
    }
    async fn catalog_cache_key(
        &self,
        _options: Value,
        _cancel: CancellationToken,
    ) -> Result<Option<String>> {
        Ok(Some("host".to_owned()))
    }
    async fn fetch_catalog(&self, _options: Value, cancel: CancellationToken) -> Result<Value> {
        let (version, initialize) = tokio::join!(
            refresh_activity("version", async {
                run(
                    self.command(&["--version"])?,
                    65536,
                    Duration::from_secs(5),
                    cancel.clone(),
                )
                .await
            }),
            refresh_activity("models", self.discover(cancel.clone())),
        );
        let version = version.ok().and_then(|output| {
            let value = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                output.stderr
            );
            catalog::executable_version(&value)
        });
        let initialize = match initialize {
            Ok(value) => value,
            Err(error) => {
                if cancel.is_cancelled() {
                    return Err(error);
                }
                tracing::warn!(error=%error,"Claude model discovery failed; omitting discovery-required models");
                Arc::new(Value::Null)
            }
        };
        let env = merged_env(&self.spec, None);
        let config_dir = storage::config_dir(&env)?;
        let mut result = refresh_activity("settings", async {
            Ok(catalog::catalog(&config_dir, version, &initialize, &env).await)
        })
        .await?;
        if cancel.is_cancelled() {
            bail!("Claude catalog refresh canceled");
        }
        // The registry merges configured models by field. Replacing native rows
        // here would discard defaults and aliases before that merge.
        if let Some(models) = result["models"].as_array_mut() {
            for model in models {
                model["provider"] = json!(self.spec.id);
            }
        }
        Ok(result)
    }
    async fn list_features(&self, config: &Value) -> Result<Vec<Value>> {
        Ok(catalog::features(config))
    }
    async fn list_commands(&self, _config: &Value) -> Result<Vec<Value>> {
        Ok(catalog::commands(
            self.discover(CancellationToken::new()).await?.as_ref(),
        ))
    }
    async fn list_importable_sessions(&self, options: Value) -> Result<Vec<Value>> {
        storage::list_importable_sessions(&merged_env(&self.spec, None), &options).await
    }
    async fn import_session(
        &self,
        input: Value,
        mut config: Value,
        mut stored_config: Value,
        context: LaunchContext,
        sink: EventSink,
    ) -> Result<ImportedSession> {
        let id = input["providerHandleId"]
            .as_str()
            .ok_or_else(|| anyhow!("Claude import requires providerHandleId"))?;
        if !config.is_object() {
            config = json!({});
        }
        config["cwd"] = input["cwd"].clone();
        stored_config["cwd"] = input["cwd"].clone();
        stored_config["provider"] = json!(self.spec.id);
        config["provider"] = json!(self.spec.id);
        let cwd = config["cwd"]
            .as_str()
            .ok_or_else(|| anyhow!("Claude import requires cwd"))?;
        if let Some(title) =
            storage::renamed_title(cwd, id, &merged_env(&self.spec, Some(&context))).await?
        {
            config["title"] = json!(title);
            stored_config["title"] = json!(title);
        }
        let persistence = json!({"provider":self.spec.id,"sessionId":id,"nativeHandle":id,"metadata":stored_config});
        let session = self
            .session(config, context, json!({}), Some(persistence.clone()), sink)
            .await?;
        let timeline = session
            .history_events
            .lock()
            .unwrap()
            .0
            .iter()
            .filter(|v| v["type"] == "timeline")
            .map(|v| json!({"item":v["item"],"timestamp":v["timestamp"]}))
            .collect();
        let provider_subagent_events = session
            .history_events
            .lock()
            .unwrap()
            .0
            .iter()
            .filter(|v| v["type"] == "provider_subagent")
            .cloned()
            .collect();
        Ok(ImportedSession {
            session,
            config: stored_config,
            persistence,
            timeline,
            provider_subagent_events,
        })
    }
    /// Sidechain and workflow transcripts are files beside the parent's; reading
    /// one never launches Claude. Inline sidechains arrived with the parent.
    async fn stream_subagent_history(
        &self,
        request: SubagentHistoryRequest,
        context: LaunchContext,
        sink: EventSink,
    ) -> Result<SubagentHistory> {
        let cwd = request.config["cwd"]
            .as_str()
            .ok_or_else(|| anyhow!("Claude requires the original working directory"))?;
        let session = request.persistence["sessionId"]
            .as_str()
            .ok_or_else(|| anyhow!("Claude subagent parent has no sessionId"))?;
        let path =
            storage::transcript_path(cwd, session, &merged_env(&self.spec, Some(&context))).await?;
        let child = request.child_id.as_str();
        let source = if request.source.is_object() {
            request.source.clone()
        } else {
            // A descriptor stored before `source`: locate it from the parent alone.
            let announced =
                projection::project_history(&self.spec.id, &storage::read_history(&path).await?);
            let mut announced = announced.iter().filter(|event| {
                event["type"] == "provider_subagent" && event["event"]["id"] == child
            });
            match announced
                .clone()
                .find(|event| event["event"]["source"].is_object())
            {
                Some(event) => event["event"]["source"].clone(),
                None if announced.next().is_some() => return Ok(SubagentHistory::Collected),
                None => {
                    bail!("Claude subagent '{child}' cannot be located from its parent transcript")
                }
            }
        };
        let live = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .find(|live| live.publishes_for(session));
        let finished = matches!(
            request.status.as_str(),
            Some("completed" | "failed" | "canceled")
        );
        let open_tail_is_live = live.is_some() && !finished;
        // Messages the snapshot holds in their final form, by API message ID.
        let final_messages = Arc::new(Mutex::new(HashSet::new()));
        let read = async {
            // A running sidechain's message may still be streaming: its records
            // are final only once one carries the API `stop_reason`. Unfinished
            // messages are left to the live stream so no snapshot row lags
            // behind live text.
            let keep_finished = |entries: &mut Vec<Value>, complete: &mut bool| {
                if open_tail_is_live {
                    let (finished, dropped) = storage::keep_finished_messages(entries);
                    *final_messages.lock().unwrap() = finished;
                    *complete &= !dropped;
                }
            };
            let events = match (source["workflowRunId"].as_str(), source["agentId"].as_str()) {
                (Some(run), _) => {
                    let (workflow, mut entries, mut complete) =
                        storage::read_workflow(&path, run).await?;
                    keep_finished(&mut entries, &mut complete);
                    projection::project_workflow(
                        &self.spec.id,
                        child,
                        &workflow,
                        &entries,
                        complete,
                    )
                }
                (None, Some(agent)) => {
                    let (mut body, others, mut complete) =
                        storage::read_subagent(&path, agent).await?;
                    keep_finished(&mut body.entries, &mut complete);
                    projection::project_subagent(
                        &self.spec.id,
                        child,
                        &source,
                        &body,
                        &others,
                        complete,
                    )
                }
                (None, None) => {
                    bail!("Claude subagent '{child}' has an unrecognized transcript locator")
                }
            };
            let read = if events.iter().all(|event| {
                event["event"]["type"] != "timeline" || event["event"]["historyComplete"] == true
            }) {
                HistoryCoverage::Complete
            } else {
                HistoryCoverage::Unverified
            };
            Ok((events, read))
        };
        // A live parent can still stream this sidechain, so the file replay goes
        // in-stream behind the rows it already published, named as the live
        // stream names them (API message ID, record uuid, tool call ID).
        if let Some(live) = live {
            let finals = final_messages.clone();
            return live
                .holds
                .publish_replay(
                    &request,
                    &self.spec.id,
                    &live.sink,
                    read,
                    move |item, snapshot| {
                        covered_by_snapshot(item, snapshot, &finals.lock().unwrap())
                    },
                )
                .await;
        }
        let (mut events, read) = read.await?;
        let coverage = request.settle(&mut events, read);
        for event in events {
            sink.emit(event).await?;
        }
        Ok(SubagentHistory::Replayed(coverage))
    }
    async fn is_available(&self, options: Value, cancel: CancellationToken) -> Result<bool> {
        if cancel.is_cancelled() {
            bail!("Claude availability probe canceled");
        }
        // A forced catalog refresh asks availability first, before any reuse.
        if options["force"] == true {
            self.initialized.clear();
        }
        let Some(program) = self.spec.command.first() else {
            return Ok(false);
        };
        let env = merged_env(&self.spec, None);
        Ok(which::which_in(program, env.get("PATH"), std::env::current_dir()?).is_ok())
    }
    async fn diagnostic(&self) -> Result<String> {
        match run(
            self.command(&["auth", "status"])?,
            65536,
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        {
            Ok(output) => Ok(format!(
                "Claude Code\nCommand: {}\nAuth: {}{}",
                self.spec
                    .command
                    .first()
                    .map(String::as_str)
                    .unwrap_or("claude"),
                String::from_utf8_lossy(&output.stdout),
                output.stderr
            )),
            Err(error) => Ok(format!("Claude Code\nAuth diagnostic failed: {error}")),
        }
    }
    // Claude has no native archive mutation; archival belongs to PSESS's store.
    async fn archive_native_session(&self, _persistence: &Value) -> Result<()> {
        Ok(())
    }
    async fn unarchive_native_session(&self, _persistence: &Value) -> Result<()> {
        Ok(())
    }
    async fn shutdown(&self) -> Result<()> {
        let sessions: Vec<_> = self
            .sessions
            .lock()
            .unwrap()
            .drain(..)
            .filter_map(|s| s.upgrade())
            .collect();
        let mut failure = None;
        for session in sessions {
            if let Err(error) = session.close().await {
                failure = Some(error);
            }
        }
        if let Some(error) = failure {
            Err(error)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone)]
struct Permission {
    request: Value,
    native_id: String,
    elicitation: Option<Arc<Elicitation>>,
}

fn claude_elicitation(request: &Value) -> Result<(Elicitation, Value)> {
    let server = mcp_elicitation::required_text(&request["mcp_server_name"], "server name")?;
    let message = request["message"]
        .as_str()
        .ok_or_else(|| anyhow!("Invalid MCP message"))?;
    let mode = match request.get("mode") {
        // Claude's SDK declares mode optional for the original form protocol.
        None => "form",
        Some(Value::String(mode)) => mode.as_str(),
        _ => bail!("Invalid Claude MCP elicitation mode"),
    };
    let elicitation = match mode {
        "form" => {
            anyhow::ensure!(
                request["url"].is_null() && request["elicitation_id"].is_null(),
                "Unexpected URL fields in Claude MCP form"
            );
            Elicitation::form(
                &request["requested_schema"],
                &request["property_order"],
                false,
            )?
        }
        "url" => {
            anyhow::ensure!(
                request["requested_schema"].is_null() && request["property_order"].is_null(),
                "Unexpected schema in Claude MCP URL request"
            );
            Elicitation::url(&request["url"], &request["elicitation_id"])?
        }
        _ => bail!("Unsupported Claude MCP elicitation mode"),
    };
    let mut public = elicitation.request(server, message);
    if let Some(title) = request["title"]
        .as_str()
        .filter(|title| !title.trim().is_empty())
    {
        public["title"] = json!(format!("{title} — {server}"));
    }
    if let Some(detail) = request["description"]
        .as_str()
        .filter(|detail| !detail.trim().is_empty())
    {
        public["description"] = json!(format!("{message}\n\n{detail}"));
    }
    Ok((elicitation, public))
}

struct State {
    config: Value,
    features: Arc<[Value]>,
    native_id: Option<String>,
    fresh_id: Option<String>,
    mode: String,
    plan_resume: Option<String>,
    runtime: Option<Arc<Transport>>,
    initialized: Value,
    restart: bool,
    closed: bool,
    active_turn: Option<String>,
    active_generation: Option<String>,
    main_running: bool,
    interrupt_pending: bool,
    unstarted: HashSet<String>,
    permissions: HashMap<String, Permission>,
    anchors: Vec<(String, Option<String>)>,
    projection: Projection,
    tasks: readiness::TaskLedger,
    task_controls: tasks::TaskControls,
    runtime_model: Option<String>,
}

impl State {
    fn background_permission(&self, request: &Value) -> bool {
        request["metadata"]["toolUseId"]
            .as_str()
            .is_some_and(|id| self.projection.background_tool(id))
    }

    fn permission_ids(&self, background: bool) -> Vec<String> {
        self.permissions
            .iter()
            .filter(|(_, permission)| self.background_permission(&permission.request) == background)
            .map(|(id, _)| id.clone())
            .collect()
    }
}

struct ClaudeSession {
    weak: Weak<Self>,
    spec: ProviderSpec,
    context: LaunchContext,
    sink: EventSink,
    /// Live rows of a child whose in-stream replay is being decided.
    holds: crate::providers::api::ChildRowHold,
    capabilities: Value,
    history_events: Mutex<(Vec<Value>, crate::providers::api::HistoryCoverage)>,
    history_skipped: Mutex<bool>,
    env: BTreeMap<String, String>,
    persist: Option<bool>,
    usage_key: String,
    gate: tokio::sync::Mutex<()>,
    state: Mutex<State>,
}

fn remember_anchor(anchors: &mut Vec<(String, Option<String>)>, frame: &Value) {
    if frame["parent_tool_use_id"].as_str().is_some() || frame["isSidechain"] == true {
        return;
    }
    let Some(id) = frame["uuid"].as_str() else {
        return;
    };
    if frame["type"] == "user" && frame["isMeta"] != true && frame["isSynthetic"] != true {
        let tool_result = frame["message"]["content"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|v| v["type"] == "tool_result"));
        if !tool_result && !anchors.iter().any(|a| a.0 == id) {
            anchors.push((id.to_owned(), None));
        }
    } else if (frame["type"] == "assistant"
        || (frame["type"] == "stream_event" && frame["event"]["type"] == "message_start"))
        && let Some(anchor) = anchors.last_mut()
    {
        anchor.1 = Some(id.to_owned());
    }
}

impl ClaudeSession {
    async fn emit(&self, events: Vec<Value>) -> Result<()> {
        for event in events {
            self.holds.emit(&self.sink, event).await?;
        }
        Ok(())
    }
    /// Whether this is the parent `session` with a live runtime that can still
    /// stream a sidechain's rows.
    fn publishes_for(&self, session: &str) -> bool {
        let state = self.state.lock().unwrap();
        !state.closed && state.runtime.is_some() && state.native_id.as_deref() == Some(session)
    }

    async fn ensure_runtime(&self) -> Result<Arc<Transport>> {
        let _gate = self.gate.lock().await;
        let (old, config, resume, fresh, tasks_changed) = {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                bail!("Claude session is closed");
            }
            if let Some(runtime) = &state.runtime
                && (!state.restart
                    || state.active_generation.as_deref() == Some(runtime.generation.as_str())
                    || state.projection.is_autonomous())
            {
                return Ok(runtime.clone());
            }
            (
                state.runtime.take(),
                state.config.clone(),
                state.native_id.clone(),
                state.fresh_id.clone(),
                state.task_controls.invalidate(false),
            )
        };
        if let Some(old) = old {
            old.close().await?;
        }
        if tasks_changed {
            self.sink.emit(tasks::changed(&self.spec.id)).await?;
        }
        let launch = options::build_launch(
            &self.spec,
            &self.context,
            &config,
            resume.as_deref(),
            fresh.as_deref(),
            self.persist,
        )?;
        let (runtime, mut incoming) =
            Transport::spawn(launch.command, self.context.cancel.clone()).await?;
        let accepted = {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                false
            } else {
                state.runtime = Some(runtime.clone());
                state.restart = false;
                state.interrupt_pending = false;
                state.tasks = readiness::TaskLedger::default();
                state.task_controls = tasks::TaskControls::default();
                true
            }
        };
        if !accepted {
            runtime.close().await?;
            bail!("Claude session closed during initialization");
        }
        let weak = self.weak.clone();
        let active = runtime.clone();
        tokio::spawn(async move {
            while let Some(frame) = incoming.recv().await {
                let Some(session) = weak.upgrade() else {
                    let _ = active.close().await;
                    return;
                };
                if !session.is_current(&active) {
                    return;
                }
                match frame {
                    Ok(frame) => {
                        if let Err(error) = session.receive(&active, frame).await {
                            session.runtime_failed(&active, &error).await;
                            return;
                        }
                        active.finish_event();
                    }
                    Err(error) => {
                        session.runtime_failed(&active, &error).await;
                        return;
                    }
                }
            }
        });
        let initialized = runtime.request(launch.initialize, CONTROL_TIMEOUT).await;
        match initialized {
            Ok(initialized) => self.state.lock().unwrap().initialized = initialized,
            Err(error) => {
                {
                    let mut state = self.state.lock().unwrap();
                    state.runtime = None;
                }
                let _ = runtime.close().await;
                return Err(error);
            }
        }
        if let Some(enabled) = launch.fast_mode {
            runtime
                .request(
                    json!({"subtype":"apply_flag_settings","settings":{"fastMode":enabled}}),
                    CONTROL_TIMEOUT,
                )
                .await?;
        }
        Ok(runtime)
    }

    fn is_current(&self, runtime: &Transport) -> bool {
        self.state
            .lock()
            .unwrap()
            .runtime
            .as_ref()
            .is_some_and(|r| r.generation == runtime.generation)
    }

    async fn runtime_failed(&self, runtime: &Transport, error: &anyhow::Error) {
        let mut events = {
            let mut state = self.state.lock().unwrap();
            if state
                .runtime
                .as_ref()
                .is_none_or(|r| r.generation != runtime.generation)
            {
                return;
            }
            state.runtime = None;
            state.active_turn = None;
            state.active_generation = None;
            state.main_running = false;
            state.interrupt_pending = false;
            state.unstarted.clear();
            let message = error.to_string();
            let mut events: Vec<_> = state.permissions.drain().map(|(id,_)|json!({"type":"permission_resolved","provider":self.spec.id,"requestId":id,"resolution":{"behavior":"deny","message":message}})).collect();
            events.extend(runtime_failure_events(
                &mut state.projection,
                &self.spec.id,
                &message,
                error.is::<StdoutFrameError>(),
            ));
            if state.task_controls.invalidate(false) {
                events.push(tasks::changed(&self.spec.id));
            }
            events
        };
        let _ = runtime.close().await;
        let diagnostic = runtime.process.stderr_tail();
        if !diagnostic.trim().is_empty() {
            for event in &mut events {
                if event["type"] == "turn_failed" {
                    event["diagnostic"] = json!(diagnostic);
                }
            }
        }
        let _ = self.emit(events).await;
    }

    async fn receive(&self, runtime: &Transport, frame: Value) -> Result<()> {
        if frame["type"] == "control_request" {
            let id = frame["request_id"]
                .as_str()
                .ok_or_else(|| anyhow!("Claude control request has no request_id"))?;
            let request = &frame["request"];
            match request["subtype"].as_str() {
                Some("can_use_tool") => {
                    let public_id = format!("permission-{}", uuid::Uuid::new_v4());
                    let permission = {
                        let mut state = self.state.lock().unwrap();
                        if state.closed
                            || state
                                .runtime
                                .as_ref()
                                .is_none_or(|active| active.generation != runtime.generation)
                        {
                            return Ok(());
                        }
                        let request = projection::permission_request(
                            &self.spec.id,
                            &public_id,
                            request,
                            state.plan_resume.as_deref(),
                        );
                        if state.interrupt_pending && !state.background_permission(&request) {
                            None
                        } else {
                            state.permissions.insert(
                                public_id.clone(),
                                Permission {
                                    request: request.clone(),
                                    native_id: id.to_owned(),
                                    elicitation: None,
                                },
                            );
                            Some(request)
                        }
                    };
                    let Some(permission) = permission else {
                        return runtime.reply(id, Ok(json!({"behavior":"deny","message":"Permission request canceled"}))).await;
                    };
                    return self.sink.emit(json!({"type":"permission_requested","provider":self.spec.id,"request":permission})).await;
                }
                Some("hook_callback") => {
                    let (events, response) = {
                        let mut state = self.state.lock().unwrap();
                        let events = state.projection.observe_hook(&request["input"]);
                        let response = options::hook_response(
                            request["callback_id"].as_str().unwrap_or(""),
                            &request["input"],
                            &state.config,
                        );
                        (events, response)
                    };
                    runtime.reply(id, response).await?;
                    return self.emit(events).await;
                }
                Some("elicitation") => {
                    let (elicitation, mut request) = match claude_elicitation(request) {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            runtime
                                .reply(id, Ok(Answer::cancel().native(false)))
                                .await?;
                            let message = format!("MCP request canceled: {error}");
                            return self.emit(vec![json!({"type":"timeline","provider":self.spec.id,
                                "item":{"type":"notification","level":"warning","message":message}})]).await;
                        }
                    };
                    let public_id = format!("permission-{}", uuid::Uuid::new_v4());
                    request["id"] = json!(public_id);
                    request["provider"] = json!(self.spec.id);
                    let interrupted = {
                        let mut state = self.state.lock().unwrap();
                        if state.closed
                            || state
                                .runtime
                                .as_ref()
                                .is_none_or(|active| active.generation != runtime.generation)
                            || state
                                .permissions
                                .values()
                                .any(|permission| permission.native_id == id)
                        {
                            return Ok(());
                        }
                        if !state.interrupt_pending {
                            state.permissions.insert(
                                public_id,
                                Permission {
                                    request: request.clone(),
                                    native_id: id.to_owned(),
                                    elicitation: Some(Arc::new(elicitation)),
                                },
                            );
                        }
                        state.interrupt_pending
                    };
                    if interrupted {
                        return runtime.reply(id, Ok(Answer::cancel().native(false))).await;
                    }
                    return self.sink.emit(json!({"type":"permission_requested","provider":self.spec.id,"request":request})).await;
                }
                _ => {
                    return runtime
                        .reply(
                            id,
                            Err(anyhow!(
                                "Unsupported Claude control request '{}'; no authority granted",
                                request["subtype"].as_str().unwrap_or("unknown")
                            )),
                        )
                        .await;
                }
            }
        }
        if frame["type"] == "control_cancel_request" {
            if let Some(id) = frame["request_id"].as_str() {
                let public_id = {
                    let mut state = self.state.lock().unwrap();
                    let public_id = state
                        .permissions
                        .iter()
                        .find(|(_, permission)| permission.native_id == id)
                        .map(|(id, _)| id.clone());
                    public_id.and_then(|id| {
                        let permission = state.permissions.remove(&id)?;
                        let resolution = if permission.elicitation.is_some() {
                            Answer::cancel().resolution()
                        } else {
                            json!({"behavior":"deny","message":"Permission request canceled"})
                        };
                        Some(json!({"type":"permission_resolved","provider":self.spec.id,"requestId":id,"resolution":resolution}))
                    })
                };
                if let Some(event) = public_id {
                    self.sink.emit(event).await?;
                }
            }
            return Ok(());
        }
        let mut mode_changed = None;
        let tasks_changed;
        let task_completed;
        let mut events = {
            let mut state = self.state.lock().unwrap();
            if state
                .runtime
                .as_ref()
                .is_none_or(|r| r.generation != runtime.generation)
            {
                return Ok(());
            }
            // Control replies bypass the event queue. Until the next native
            // start, a buffered parent result (even success) belongs to Stop.
            if state.interrupt_pending && frame["parent_tool_use_id"].is_null() {
                match frame["type"].as_str() {
                    Some("assistant" | "stream_event") => return Ok(()),
                    Some("result") => {
                        state.interrupt_pending = false;
                        return Ok(());
                    }
                    _ => {}
                }
            }
            state.tasks.observe(&frame);
            task_completed = state.task_controls.completion(&frame);
            tasks_changed = state.task_controls.observe(&frame);
            if frame["parent_tool_use_id"].as_str().is_some() {
                state.projection.project(&frame)
            } else {
                if let Some(id) = frame["session_id"].as_str().filter(|id| !id.is_empty()) {
                    state.native_id = Some(id.into());
                    state.fresh_id = None;
                }
                if frame["type"] == "system" {
                    // Claude reports its mode at each turn and when a permission
                    // response or plan approval switches it.
                    if matches!(frame["subtype"].as_str(), Some("init" | "status"))
                        && let Some(mode) = frame["permissionMode"].as_str()
                    {
                        if state.mode != mode {
                            mode_changed = Some(mode.to_owned());
                        }
                        state.mode = mode.to_owned();
                        state.config["modeId"] = json!(mode);
                        if mode != "plan" {
                            state.plan_resume = Some(mode.to_owned());
                        }
                    }
                    match frame["subtype"].as_str() {
                        Some("init") => {
                            state.main_running = true;
                            state.runtime_model = frame["model"].as_str().map(str::to_owned);
                            state.interrupt_pending = false;
                        }
                        Some("commands_changed") => {
                            state.initialized["commands"] = frame["commands"].clone()
                        }
                        Some("session_state_changed") if !state.interrupt_pending => {
                            state.main_running = frame["state"] != "idle"
                        }
                        _ => {}
                    }
                }
                if frame["type"] == "command_lifecycle" && frame["state"] != "queued" {
                    let ours = frame["command_uuid"]
                        .as_str()
                        .is_some_and(|id| state.unstarted.remove(id));
                    if frame["state"] == "started" && (ours || !state.interrupt_pending) {
                        state.interrupt_pending = false;
                        state.main_running = true;
                    }
                }
                remember_anchor(&mut state.anchors, &frame);
                if frame["type"] == "result" && frame["parent_tool_use_id"].as_str().is_none() {
                    state.main_running = false;
                    let aborted = frame["errors"].as_array().is_some_and(|errors| {
                        errors.iter().filter_map(Value::as_str).any(|text| {
                            text.split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                                .any(|word| word.eq_ignore_ascii_case("aborted"))
                        })
                    });
                    if frame["subtype"] != "success" && aborted {
                        return Ok(());
                    }
                    state.active_turn = None;
                    state.active_generation = None;
                }
                state.projection.project(&frame)
            }
        };
        if let Some(row) = task_completed {
            events
                .push(json!({"type":"provider_job_history","provider":self.spec.id,"rows":[row]}));
        }
        if tasks_changed {
            events.push(tasks::changed(&self.spec.id));
        }
        if let Some(mode) = mode_changed {
            events.push(json!({"type":"mode_changed","provider":self.spec.id,"currentModeId":mode,"availableModes":catalog::mode_catalog(&self.env).session_modes()}));
        }
        self.emit(events).await
    }

    async fn deny_permissions(&self, ids: Vec<String>, message: &str) -> Result<()> {
        for id in ids {
            if !self.state.lock().unwrap().permissions.contains_key(&id) {
                continue;
            }
            if let Err(error) = self
                .respond_to_permission(&id, json!({"behavior":"deny","message":message}))
                .await
            {
                self.sink
                    .emit(json!({"type":"timeline","provider":self.spec.id,"item":{
                        "type":"notification","level":"warning",
                        "message":format!("Could not dismiss Claude permission: {error}")
                    }}))
                    .await?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl AgentSession for ClaudeSession {
    fn provider(&self) -> &str {
        &self.spec.id
    }
    fn native_id(&self) -> Option<String> {
        self.state.lock().unwrap().native_id.clone()
    }
    fn capabilities(&self) -> &Value {
        &self.capabilities
    }
    fn features(&self) -> Arc<[Value]> {
        self.state.lock().unwrap().features.clone()
    }
    fn initial_timeline(&self) -> &[Value] {
        &[]
    }
    fn describe_persistence(&self) -> Option<Value> {
        let state = self.state.lock().unwrap();
        let id = state.native_id.as_ref()?;
        let mut metadata = state.config.clone();
        if let Some(object) = metadata.as_object_mut() {
            object.remove("providerOptions");
            object.remove("mcpServers");
            object.remove("toolPolicy");
            object.remove("daemonAppendSystemPrompt");
        }
        Some(json!({"provider":self.spec.id,"sessionId":id,"nativeHandle":id,"metadata":metadata}))
    }
    fn pending_permissions(&self) -> Vec<Value> {
        self.state
            .lock()
            .unwrap()
            .permissions
            .values()
            .map(|permission| permission.request.clone())
            .collect()
    }
    fn independent_permission_ids(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        if state.closed
            || state
                .runtime
                .as_ref()
                .is_none_or(|runtime| !runtime.is_healthy())
        {
            return Vec::new();
        }
        state.permission_ids(true)
    }
    fn usage_session(&self) -> Option<Value> {
        let state = self.state.lock().unwrap();
        if state.closed {
            return None;
        }
        Some(
            json!({"provider":self.spec.id,"model":state.config["model"],"env":self.env,"sessionKey":self.usage_key}),
        )
    }

    fn provider_tasks(&self) -> Vec<Value> {
        let state = self.state.lock().unwrap();
        if !state.closed && state.runtime.as_ref().is_some_and(|r| r.is_healthy()) {
            state.task_controls.list()
        } else {
            Vec::new()
        }
    }

    async fn stop_provider_task(&self, token: uuid::Uuid) -> Result<()> {
        // Never start or resume a runtime to deliver a task action.
        let _gate = self.gate.lock().await;
        let (runtime, request) = {
            let mut state = self.state.lock().unwrap();
            let runtime = state
                .runtime
                .as_ref()
                .filter(|r| !state.closed && r.is_healthy())
                .cloned()
                .ok_or_else(|| anyhow!("Claude has no live task runtime"))?;
            // Do not act while an already-read lifecycle frame could revoke the
            // offer. The runtime may still report an error if the task settles
            // concurrently with delivery to stdin.
            if runtime.has_incoming_events() {
                bail!("Claude task state is updating; try again");
            }
            let request = state
                .task_controls
                .claim_stop(token)
                .ok_or_else(|| anyhow!("That Claude task is no longer stoppable"))?;
            (runtime, request)
        };
        let result = runtime.request(request, Duration::from_secs(5)).await;
        self.sink.emit(tasks::changed(&self.spec.id)).await?;
        result?;
        Ok(())
    }

    async fn unload_readiness(&self) -> UnloadReadiness {
        let state = self.state.lock().unwrap();
        let Some(runtime) = state.runtime.as_ref().filter(|_| !state.closed) else {
            return UnloadReadiness::Unknown;
        };
        let tasks = state.tasks.readiness();
        if self.persist == Some(false)
            || state
                .native_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
            || !runtime.is_healthy()
            || tasks == UnloadReadiness::Unknown
        {
            return UnloadReadiness::Unknown;
        }
        if state.active_turn.is_some()
            || state.main_running
            || state.interrupt_pending
            || !state.unstarted.is_empty()
            || !state.permissions.is_empty()
            || state.projection.active_turn_id().is_some()
            || state.projection.is_autonomous()
            || state.projection.is_compacting()
            || state.projection.has_unterminated_tasks()
            || runtime.has_pending_requests()
            || runtime.has_incoming_events()
            || tasks == UnloadReadiness::Busy
        {
            return UnloadReadiness::Busy;
        }
        UnloadReadiness::Ready
    }

    async fn start_turn(&self, prompt: Value, options: Value) -> Result<Value> {
        if prompt
            .as_str()
            .is_some_and(|text| text.split_whitespace().next() == Some("/rewind"))
        {
            return self.rewind_command(&prompt).await;
        }
        let (message, turn_id, events) = {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                bail!("Claude session is closed");
            }
            if state.active_turn.is_some() {
                bail!("A foreground turn is already active");
            }
            let message = prompt::user_message(&prompt, state.native_id.as_deref())?;
            let turn_id = state.projection.next_foreground_turn_id();
            state.active_turn = Some(turn_id.clone());
            remember_anchor(&mut state.anchors, &message);
            let events = state.projection.begin_turn(turn_id.clone());
            (message, turn_id, events)
        };
        self.emit(events).await?;
        let runtime = match self.ensure_runtime().await {
            Ok(runtime) => runtime,
            Err(error) => {
                let events = {
                    let mut state = self.state.lock().unwrap();
                    state.active_turn = None;
                    state.projection.runtime_failed(&error.to_string())
                };
                self.emit(events).await?;
                return Ok(json!({"turnId":turn_id}));
            }
        };
        {
            let mut state = self.state.lock().unwrap();
            if state.active_turn.as_deref() != Some(&turn_id) {
                return Ok(json!({"turnId":turn_id}));
            }
            state.active_generation = Some(runtime.generation.clone());
            state
                .unstarted
                .insert(message["uuid"].as_str().unwrap().into());
        }
        if let Err(error) = runtime.process.write_json(&message).await {
            self.runtime_failed(&runtime, &error).await;
            return Err(error);
        }
        let mut user = message;
        if let Some(id) = options["clientMessageId"].as_str() {
            user["clientMessageId"] = json!(id);
        }
        let events = self.state.lock().unwrap().projection.project(&user);
        self.emit(events).await?;
        Ok(json!({"turnId":turn_id}))
    }

    async fn steer_active_turn(&self, prompt: Value, options: Value) -> Result<Value> {
        if prompt.as_str().is_some_and(|p| p.trim().starts_with('/')) {
            return Ok(json!({"status":"unavailable"}));
        }
        let (runtime, message, permissions) = {
            let mut state = self.state.lock().unwrap();
            let active_turn = state
                .active_turn
                .as_deref()
                .or_else(|| state.projection.active_turn_id());
            if active_turn != options["expectedTurnId"].as_str()
                || active_turn.is_none()
                || state.projection.is_compacting()
            {
                return Ok(json!({"status":"unavailable"}));
            }
            let Some(runtime) = state.runtime.clone() else {
                return Ok(json!({"status":"unavailable"}));
            };
            let mut message = prompt::user_message(&prompt, state.native_id.as_deref())?;
            message["priority"] = json!("next");
            state
                .unstarted
                .insert(message["uuid"].as_str().unwrap().into());
            let permissions = if options["clearPendingPermissions"] == true {
                state.permission_ids(false)
            } else {
                Vec::new()
            };
            (runtime, message, permissions)
        };
        if let Err(error) = runtime.process.write_json(&message).await {
            self.state
                .lock()
                .unwrap()
                .unstarted
                .remove(message["uuid"].as_str().unwrap());
            return Err(error);
        }
        // A queued steer can be consumed much later. It answers only cards
        // that were pending when the user sent it, not subsequent requests.
        self.deny_permissions(
            permissions,
            "The user answered with a message instead of approving. Their message follows.",
        )
        .await?;
        Ok(json!({"status":"accepted"}))
    }

    async fn stream_history(
        &self,
        sink: EventSink,
    ) -> Result<crate::providers::api::HistoryCoverage> {
        let skipped = std::mem::take(&mut *self.history_skipped.lock().unwrap());
        if skipped {
            let (cwd, id) = {
                let state = self.state.lock().unwrap();
                (
                    state.config["cwd"].as_str().unwrap_or("").to_owned(),
                    state.native_id.clone(),
                )
            };
            if let Some(id) = id {
                let path = storage::transcript_path(&cwd, &id, &self.env).await?;
                let before = storage::native_revision(&path).await;
                let history = storage::read_history(&path).await?;
                let after = storage::native_revision(&path).await;
                let mut anchors = Vec::new();
                for entry in &history.parent_entries {
                    remember_anchor(&mut anchors, entry);
                }
                let mut events = projection::project_history(&self.spec.id, &history);
                if history.complete
                    && history.subagents.is_empty()
                    && history.workflows.is_empty()
                    && before.is_some()
                    && before == after
                {
                    events.push(json!({"type":"history_checkpoint",
                        "revision":{"native":before,"anchors":anchors}}));
                }
                self.state.lock().unwrap().anchors = anchors;
                *self.history_events.lock().unwrap() = (
                    events,
                    if history.complete {
                        HistoryCoverage::Complete
                    } else {
                        HistoryCoverage::Unverified
                    },
                );
            }
        }
        let (events, coverage) = std::mem::replace(
            &mut *self.history_events.lock().unwrap(),
            (
                Vec::new(),
                crate::providers::api::HistoryCoverage::Unverified,
            ),
        );
        for event in events {
            sink.emit(event).await?;
        }
        Ok(coverage)
    }
    async fn history_revision(&self) -> Option<Value> {
        let (cwd, id, anchors) = {
            let state = self.state.lock().unwrap();
            if state.tasks.readiness() != UnloadReadiness::Ready {
                return None;
            }
            (
                state.config["cwd"].as_str()?.to_owned(),
                state.native_id.clone()?,
                state.anchors.clone(),
            )
        };
        let path = storage::transcript_path(&cwd, &id, &self.env).await.ok()?;
        let native = storage::native_revision(&path).await?;
        Some(json!({"native":native,"anchors":anchors}))
    }
    async fn runtime_info(&self) -> Result<Value> {
        let state = self.state.lock().unwrap();
        let runtime_model = state.runtime_model.as_deref().map(str::trim);
        let model = catalog::normalize_runtime_model_id(runtime_model)
            .or_else(|| state.config["model"].as_str())
            .or_else(|| runtime_model.filter(|id| !matches!(*id, "" | "<synthetic>")));
        let mut info = json!({"provider":self.spec.id,"sessionId":state.native_id,"model":model,"modeId":state.mode});
        if let Some(model) = &state.runtime_model {
            info["extra"] = json!({"runtimeModel":model});
        }
        Ok(info)
    }
    async fn available_modes(&self) -> Result<Vec<Value>> {
        Ok(catalog::mode_catalog(&self.env).session_modes())
    }
    async fn current_mode(&self) -> Result<Option<String>> {
        Ok(Some(self.state.lock().unwrap().mode.clone()))
    }
    async fn set_mode(&self, mode: &str) -> Result<Option<Value>> {
        options::validate_mode(mode, &self.env)?;
        let runtime = self.ensure_runtime().await?;
        runtime
            .request(
                json!({"subtype":"set_permission_mode","mode":mode}),
                CONTROL_TIMEOUT,
            )
            .await?;
        let mut state = self.state.lock().unwrap();
        if mode == "plan" {
            if state.mode != "plan" {
                state.plan_resume = Some(state.mode.clone());
            }
        } else {
            state.plan_resume = Some(mode.into());
        }
        state.mode = mode.into();
        state.config["modeId"] = json!(mode);
        Ok(None)
    }

    async fn respond_to_permission(
        &self,
        request_id: &str,
        response: Value,
    ) -> Result<Option<Value>> {
        let (permission, runtime, resume) = {
            let state = self.state.lock().unwrap();
            let request =
                state.permissions.get(request_id).cloned().ok_or_else(|| {
                    anyhow!("No pending permission request with id '{request_id}'")
                })?;
            let runtime = state
                .runtime
                .clone()
                .ok_or_else(|| anyhow!("Claude permission transport closed"))?;
            (request, runtime, state.plan_resume.clone())
        };
        if let Some(elicitation) = permission.elicitation {
            let answer = elicitation.answer(&response)?;
            let resolution = answer.resolution();
            self.state
                .lock()
                .unwrap()
                .permissions
                .remove(request_id)
                .ok_or_else(|| {
                    anyhow!("MCP request '{request_id}' was already resolved or canceled")
                })?;
            if let Err(error) = runtime
                .reply(&permission.native_id, Ok(answer.native(false)))
                .await
            {
                let _ = self.emit(vec![json!({"type":"permission_resolved","provider":self.spec.id,"requestId":request_id,
                    "resolution":{"behavior":"deny","message":"MCP response delivery could not be confirmed"}})]).await;
                return Err(error);
            }
            self.emit(vec![json!({"type":"permission_resolved","provider":self.spec.id,"requestId":request_id,"resolution":resolution})]).await?;
            return Ok(None);
        }
        let request = permission.request;
        let native_response = projection::permission_response(&request, &response)?;
        if request["kind"] == "plan" && response["behavior"] == "allow" {
            let prior = resume
                .as_deref()
                .filter(|m| matches!(*m, "bypassPermissions" | "auto"));
            let mode = if response["selectedActionId"] == "implement_resume" {
                prior.unwrap_or("acceptEdits")
            } else {
                "acceptEdits"
            };
            self.set_mode(mode).await?;
        }
        self.state
            .lock()
            .unwrap()
            .permissions
            .remove(request_id)
            .ok_or_else(|| {
                anyhow!("Permission request '{request_id}' was already resolved or canceled")
            })?;
        // "Allow all edits for this session" switches Claude's mode with the reply.
        let granted_mode = native_response["updatedPermissions"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .filter(|update| update["type"] == "setMode" && update["destination"] == "session")
            .find_map(|update| update["mode"].as_str())
            .map(str::to_owned);
        runtime
            .reply(&permission.native_id, Ok(native_response))
            .await?;
        if let Some(mode) = granted_mode {
            let mut state = self.state.lock().unwrap();
            if mode != "plan" {
                state.plan_resume = Some(mode.clone());
            }
            state.config["modeId"] = json!(mode);
            state.mode = mode;
        }
        self.emit(projection::permission_resolution_events(
            &self.spec.id,
            &request,
            &response,
        ))
        .await?;
        Ok(None)
    }

    async fn interrupt(&self) -> Result<()> {
        let (runtime, turn, unstarted) = {
            let state = self.state.lock().unwrap();
            let Some(turn) = state.projection.active_turn_id() else {
                return Ok(());
            };
            (
                state.runtime.clone(),
                turn.to_owned(),
                state.unstarted.iter().cloned().collect::<Vec<_>>(),
            )
        };
        let mut interrupted = false;
        if let Some(runtime) = runtime {
            let mut withdrew_all = true;
            for id in unstarted {
                match runtime
                    .request(
                        json!({"subtype":"cancel_async_message","message_uuid":id}),
                        Duration::from_secs(3),
                    )
                    .await
                {
                    Ok(response) if response["cancelled"] == true => {
                        self.state.lock().unwrap().unstarted.remove(&id);
                    }
                    _ => withdrew_all = false,
                }
            }
            // Idle sessions can still own background tasks. Interrupt the
            // main session only if it could have taken the captured prompt.
            let started = {
                let state = self.state.lock().unwrap();
                if state.projection.active_turn_id() != Some(&turn) {
                    return Ok(());
                }
                state.main_running
            };
            if started || !withdrew_all {
                let result = runtime
                    .request(json!({"subtype":"interrupt"}), Duration::from_secs(3))
                    .await;
                if self.state.lock().unwrap().projection.active_turn_id() != Some(&turn) {
                    return Ok(());
                }
                result?;
                interrupted = true;
            }
        }
        // Refusal or a dropped timeout future must leave the run, its
        // approval cards and its task controls available for retry.
        let (permissions, events) = {
            let mut state = self.state.lock().unwrap();
            if state.projection.active_turn_id() != Some(&turn) {
                return Ok(());
            }
            state.active_turn = None;
            state.active_generation = None;
            state.main_running = false;
            state.interrupt_pending |= interrupted;
            state.unstarted.clear();
            let permissions = state.permission_ids(false);
            let mut events = state.projection.interrupt();
            if interrupted && state.task_controls.invalidate(true) {
                events.push(tasks::changed(&self.spec.id));
            }
            (permissions, events)
        };
        self.deny_permissions(permissions, "Permission request canceled")
            .await?;
        self.emit(events).await
    }

    async fn close(&self) -> Result<()> {
        let (runtime, id, cwd, events, elicitations) = {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                return Ok(());
            }
            state.closed = true;
            state.active_turn = None;
            state.active_generation = None;
            let mut elicitations = Vec::new();
            let mut events: Vec<_> = state.permissions.drain().map(|(id, permission)| {
                let resolution = if permission.elicitation.is_some() {
                    elicitations.push(permission.native_id);
                    Answer::cancel().resolution()
                } else {
                    json!({"behavior":"deny","message":"Claude session closed"})
                };
                json!({"type":"permission_resolved","provider":self.spec.id,"requestId":id,"resolution":resolution})
            }).collect();
            events.extend(state.projection.interrupt());
            if state.task_controls.invalidate(false) {
                events.push(tasks::changed(&self.spec.id));
            }
            (
                state.runtime.take(),
                state.native_id.clone(),
                state.config["cwd"].as_str().unwrap_or("").to_owned(),
                events,
                elicitations,
            )
        };
        if let Some(runtime) = runtime {
            for id in elicitations {
                let _ = runtime.reply(&id, Ok(Answer::cancel().native(false))).await;
            }
            runtime.close().await?;
        }
        let _ = self.emit(events).await;
        if self.persist == Some(false)
            && let Some(id) = id
            && let Ok(path) = storage::transcript_path(&cwd, &id, &self.env).await
        {
            match tokio::fs::remove_file(path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
    async fn list_commands(&self) -> Result<Vec<Value>> {
        self.ensure_runtime().await?;
        Ok(catalog::commands(&self.state.lock().unwrap().initialized))
    }
    async fn set_model(&self, model: Option<&str>) -> Result<()> {
        let model = model.map(str::trim).filter(|m| !m.is_empty());
        let runtime = self.ensure_runtime().await?;
        runtime
            .request(
                json!({"subtype":"set_model","model":model}),
                CONTROL_TIMEOUT,
            )
            .await?;
        let (disable_fast, thinking_changed) = {
            let mut state = self.state.lock().unwrap();
            state.config["model"] = json!(model);
            state.runtime_model = None;
            let changed =
                catalog::validate_thinking(model, state.config["thinkingOptionId"].as_str())
                    .is_err();
            if changed {
                state.config["thinkingOptionId"] =
                    json!(catalog::disabled_thinking_fallback(model));
                state.restart = true;
            }
            state
                .projection
                .set_context_window(catalog::context_window(model));
            state.features = Arc::from(catalog::features(&state.config));
            (
                !catalog::supports_fast(model)
                    && state.config["featureValues"]["fast_mode"] == true,
                changed.then(|| state.config["thinkingOptionId"].clone()),
            )
        };
        if let Some(option) = thinking_changed {
            self.sink.emit(json!({"type":"thinking_option_changed","provider":self.spec.id,"thinkingOptionId":option})).await?;
        }
        if disable_fast {
            self.set_feature("fast_mode", json!(false)).await?;
        }
        Ok(())
    }
    async fn set_thinking_option(&self, option: Option<&str>) -> Result<Option<Value>> {
        let option = option.filter(|o| !o.is_empty() && *o != "default");
        let mut state = self.state.lock().unwrap();
        catalog::validate_thinking(state.config["model"].as_str(), option)?;
        state.config["thinkingOptionId"] = json!(option);
        state.restart = true;
        Ok(state
            .projection
            .active_turn_id()
            .map(|_| json!({"type":"warning","message":"Thinking level applies next turn"})))
    }
    async fn set_feature(&self, feature: &str, value: Value) -> Result<()> {
        if feature != "fast_mode" {
            bail!("Unknown Claude feature: {feature}");
        }
        let enabled = value
            .as_bool()
            .ok_or_else(|| anyhow!("Claude fast_mode must be a boolean"))?;
        let runtime = {
            let state = self.state.lock().unwrap();
            if enabled && !catalog::supports_fast(state.config["model"].as_str()) {
                bail!("Claude fast mode is not available for this model");
            }
            state.runtime.clone()
        };
        if let Some(runtime) = runtime {
            runtime
                .request(
                    json!({"subtype":"apply_flag_settings","settings":{"fastMode":enabled}}),
                    CONTROL_TIMEOUT,
                )
                .await?;
        }
        let mut state = self.state.lock().unwrap();
        state.config["featureValues"]["fast_mode"] = json!(enabled);
        state.features = Arc::from(catalog::features(&state.config));
        Ok(())
    }

    async fn rewind(&self, target: RewindTarget, message_id: &str) -> Result<()> {
        {
            if self.state.lock().unwrap().active_turn.is_some() {
                bail!("Cannot rewind while a Claude foreground turn is active");
            }
        }
        if matches!(target, RewindTarget::Files | RewindTarget::Both) {
            let runtime = self.ensure_runtime().await?;
            let result = runtime
                .request(
                    json!({"subtype":"rewind_files","user_message_id":message_id,"dry_run":false}),
                    CONTROL_TIMEOUT,
                )
                .await?;
            if result["canRewind"] != true {
                bail!(
                    "{}",
                    result["error"]
                        .as_str()
                        .unwrap_or("No file checkpoint available")
                );
            }
        }
        if matches!(target, RewindTarget::Conversation | RewindTarget::Both) {
            let (id, cwd, cut) = {
                let state = self.state.lock().unwrap();
                let index = state
                    .anchors
                    .iter()
                    .position(|a| a.0 == message_id)
                    .ok_or_else(|| {
                        anyhow!(
                            "Claude rewind target {message_id} is not in the tracked conversation"
                        )
                    })?;
                let cut = state.anchors[..index]
                    .iter()
                    .rev()
                    .find_map(|a| a.1.clone());
                (
                    state.native_id.clone(),
                    state.config["cwd"].as_str().unwrap_or("").to_owned(),
                    cut,
                )
            };
            let fresh = cut.is_none();
            let next = if let Some(cut) = cut {
                let id = id
                    .as_deref()
                    .ok_or_else(|| anyhow!("Cannot fork Claude session without native ID"))?;
                let path = storage::transcript_path(&cwd, id, &self.env).await?;
                storage::fork_session(&path, id, Some(&cut)).await?
            } else {
                uuid::Uuid::new_v4().to_string()
            };
            let old = {
                let mut state = self.state.lock().unwrap();
                state.native_id = Some(next.clone());
                state.fresh_id = fresh.then(|| next.clone());
                state.restart = true;
                state.anchors.clear();
                state.initialized = Value::Null;
                state.projection.reset_conversation();
                state.runtime.take()
            };
            if let Some(old) = old {
                old.close().await?;
            }
            *self.history_events.lock().unwrap() = (
                Vec::new(),
                if fresh {
                    crate::providers::api::HistoryCoverage::Complete
                } else {
                    crate::providers::api::HistoryCoverage::Unverified
                },
            );
            if !fresh {
                let path = storage::transcript_path(&cwd, &next, &self.env).await?;
                let history = storage::read_history(&path).await?;
                *self.history_events.lock().unwrap() = (
                    projection::project_history(&self.spec.id, &history),
                    if history.complete {
                        crate::providers::api::HistoryCoverage::Complete
                    } else {
                        crate::providers::api::HistoryCoverage::Unverified
                    },
                );
                let mut state = self.state.lock().unwrap();
                for entry in history.parent_entries {
                    remember_anchor(&mut state.anchors, &entry);
                }
            }
            self.sink
                .emit(json!({"type":"thread_started","provider":self.spec.id,"sessionId":next}))
                .await?;
        }
        Ok(())
    }
}

impl ClaudeSession {
    async fn rewind_command(&self, prompt: &Value) -> Result<Value> {
        let explicit = prompt
            .as_str()
            .unwrap_or("")
            .split_whitespace()
            .nth(1)
            .map(str::to_owned);
        let (turn_id, events) = {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                bail!("Claude session is closed");
            }
            if state.active_turn.is_some() {
                bail!("A foreground turn is already active");
            }
            let turn_id = state.projection.next_foreground_turn_id();
            state.active_turn = Some(turn_id.clone());
            state.active_generation = None;
            let events = state.projection.begin_turn(turn_id.clone());
            (turn_id, events)
        };
        self.emit(events).await?;
        let session = self
            .weak
            .upgrade()
            .ok_or_else(|| anyhow!("Claude session released"))?;
        let task_turn = turn_id.clone();
        tokio::spawn(async move {
            let result = session.attempt_file_rewind(explicit.as_deref()).await;
            let owned = {
                let mut state = session.state.lock().unwrap();
                if state.active_turn.as_deref() != Some(task_turn.as_str()) {
                    false
                } else {
                    state.active_turn = None;
                    state.active_generation = None;
                    state.projection.end_turn();
                    true
                }
            };
            if !owned {
                return;
            }
            let events = match result {
                Ok(text) => vec![
                    json!({"type":"timeline","provider":session.spec.id,"turnId":task_turn,"item":{"type":"assistant_message","text":text}}),
                    json!({"type":"turn_completed","provider":session.spec.id,"turnId":task_turn}),
                ],
                Err(error) => vec![
                    json!({"type":"turn_failed","provider":session.spec.id,"turnId":task_turn,"error":error.to_string()}),
                ],
            };
            let _ = session.emit(events).await;
        });
        Ok(json!({"turnId":turn_id}))
    }

    async fn attempt_file_rewind(&self, explicit: Option<&str>) -> Result<String> {
        let candidates = if let Some(id) = explicit {
            uuid::Uuid::parse_str(id).map_err(|_| {
                anyhow!("Invalid message UUID. Usage: /rewind <user_message_uuid> or /rewind")
            })?;
            vec![id.to_owned()]
        } else {
            self.state
                .lock()
                .unwrap()
                .anchors
                .iter()
                .rev()
                .map(|a| a.0.clone())
                .collect::<Vec<_>>()
        };
        if candidates.is_empty() {
            bail!("No prior user message available to rewind. Use /rewind <user_message_uuid>.");
        }
        let mut failure =
            anyhow!("No rewind checkpoints are currently available for this session.");
        for id in candidates {
            self.state.lock().unwrap().restart = true;
            let result = async {
                let runtime = self.ensure_runtime().await?;
                runtime
                    .request(
                        json!({"subtype":"rewind_files","user_message_id":id,"dry_run":false}),
                        CONTROL_TIMEOUT,
                    )
                    .await
            }
            .await;
            match result {
                Ok(result) if result["canRewind"] == true => {
                    let mut stats = Vec::new();
                    if let Some(files) = result["filesChanged"].as_array() {
                        stats.push(format!(
                            "{} file{}",
                            files.len(),
                            if files.len() == 1 { "" } else { "s" }
                        ));
                    }
                    if let Some(count) = result["insertions"].as_u64() {
                        stats.push(format!("{count} insertions"));
                    }
                    if let Some(count) = result["deletions"].as_u64() {
                        stats.push(format!("{count} deletions"));
                    }
                    return Ok(if stats.is_empty() {
                        format!("Rewound tracked files to message {id}.")
                    } else {
                        format!(
                            "Rewound tracked files to message {id} ({}).",
                            stats.join(", ")
                        )
                    });
                }
                Ok(result) if result["canRewind"] == false => {
                    failure = anyhow!(
                        "{}",
                        result["error"]
                            .as_str()
                            .unwrap_or("No file checkpoint found")
                    )
                }
                Ok(_) => {
                    bail!("Claude rewind reply omitted canRewind; mutation outcome is unknown")
                }
                Err(error) => {
                    self.state.lock().unwrap().restart = true;
                    // A lost control reply does not prove that files were left
                    // untouched. Only an explicit canRewind:false may try an
                    // older checkpoint.
                    return Err(error);
                }
            }
            if explicit.is_some() {
                break;
            }
        }
        Err(failure)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn idle_claude_reports_framing_failure_but_not_ordinary_exit() {
        use crate::providers::jsonl::LineError;

        let mut projection = Projection::new("claude");
        assert!(
            runtime_failure_events(
                &mut projection,
                "claude",
                "Claude process output closed",
                false
            )
            .is_empty()
        );
        let message = StdoutFrameError(LineError::Unterminated).to_string();
        let events = runtime_failure_events(&mut projection, "claude", &message, true);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["item"]["type"], "notification");
        assert_eq!(events[0]["item"]["message"], message);
    }

    async fn control_session(
        root: &tempfile::TempDir,
        script: &str,
    ) -> Result<(
        Arc<ClaudeSession>,
        Arc<Transport>,
        tokio::sync::mpsc::Receiver<Value>,
        tokio::sync::mpsc::Receiver<Result<Value>>,
    )> {
        let cancel = CancellationToken::new();
        let (sink, events) = EventSink::channel(32, cancel.child_token());
        let provider = ClaudeProvider::new(ProviderSpec {
            id: "custom-claude".into(),
            family: "claude".into(),
            command: Vec::new(),
            env: BTreeMap::new(),
            options: json!({}),
            defaults: json!({}),
            runtime_settings: json!({}),
            configured_models: Vec::new(),
        });
        let session = provider
            .session(
                json!({"cwd":root.path()}),
                LaunchContext {
                    agent_id: "elicitation-test".into(),
                    home: root.path().into(),
                    executable: std::env::current_exe()?,
                    env: BTreeMap::new(),
                    mcp_servers: json!({}),
                    tool_catalog: json!([]),
                    tool_manifest: json!([]),
                    tool_executor: None,
                    cancel: cancel.child_token(),
                },
                json!({}),
                None,
                sink,
            )
            .await?;
        let (runtime, incoming) = Transport::spawn(
            CommandSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: Some(root.path().into()),
                env: BTreeMap::new(),
                clear_env: true,
            },
            cancel.child_token(),
        )
        .await?;
        session.state.lock().unwrap().runtime = Some(runtime.clone());
        Ok((session, runtime, events, incoming))
    }

    const CONTROL_SCRIPT: &str = r#"
while IFS= read -r line; do
    case "$line" in
        *'"type":"control_request"'*)
            id=${line#*'"request_id":"'}
            id=${id%%'"'*}
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
            ;;
        *) printf '{"type":"test/wire","frame":%s}\n' "$line" ;;
    esac
done
"#;

    #[tokio::test]
    async fn claude_repeated_init_keeps_the_native_limit_for_a_new_model() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (session, runtime, mut events, _incoming) =
            control_session(&root, CONTROL_SCRIPT).await?;
        let init = json!({"type":"system","subtype":"init","model":"claude-future-6"});
        session.receive(&runtime, init.clone()).await?;
        assert_eq!(session.runtime_info().await?["model"], "claude-future-6");
        session
            .receive(
                &runtime,
                json!({"type":"result","subtype":"success","usage":{"input_tokens":10},
                    "modelUsage":{"claude-future-6":{"contextWindow":800000}}}),
            )
            .await?;
        session.receive(&runtime, init).await?;
        session
            .receive(
                &runtime,
                json!({"type":"stream_event","event":{"type":"message_start",
                    "message":{"usage":{"input_tokens":20}}}}),
            )
            .await?;
        let update = std::iter::from_fn(|| events.try_recv().ok())
            .find(|event| event["type"] == "usage_updated")
            .unwrap();
        assert_eq!(
            update["usage"]["contextWindowMaxTokens"].as_f64(),
            Some(800_000.0)
        );
        runtime.close().await
    }

    #[tokio::test]
    async fn claude_interruption_refusal_keeps_turn_and_permission_live() -> Result<()> {
        let root = tempfile::tempdir()?;
        let script = r#"
while IFS= read -r line; do
    case "$line" in
        *'"type":"control_request"'*)
            id=${line#*'"request_id":"'}
            id=${id%%'"'*}
            printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"Stop refused"}}\n' "$id"
            ;;
    esac
done
"#;
        let (session, runtime, mut events, _incoming) = control_session(&root, script).await?;
        let first = session.start_turn(json!("first"), json!({})).await?;
        session
            .receive(&runtime, json!({"type":"system","subtype":"init"}))
            .await?;
        session
            .receive(
                &runtime,
                json!({"type":"control_request","request_id":"tool",
            "request":{"subtype":"can_use_tool","tool_name":"Read","input":{}}}),
            )
            .await?;
        let pending = session.pending_permissions();
        assert_eq!(pending.len(), 1);
        while events.try_recv().is_ok() {}
        assert_eq!(
            session.interrupt().await.unwrap_err().to_string(),
            "Stop refused"
        );
        assert_eq!(session.pending_permissions(), pending);
        assert!(events.try_recv().is_err());
        assert!(
            session
                .start_turn(json!("replacement"), json!({}))
                .await
                .is_err()
        );
        session
            .receive(&runtime, json!({"type":"result","subtype":"success"}))
            .await?;
        let completed = events.try_recv()?;
        assert_eq!(completed["type"], "turn_completed");
        assert_eq!(completed["turnId"], first["turnId"]);
        runtime.close().await
    }

    #[tokio::test]
    async fn claude_interruption_fences_parent_output_without_stopping_background_work()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let (session, runtime, mut events, _incoming) =
            control_session(&root, CONTROL_SCRIPT).await?;
        let first = session.start_turn(json!("first"), json!({})).await?;
        let init = json!({"type":"system","subtype":"init","session_id":"s","claude_code_version":"2.1.330"});
        session.receive(&runtime, init.clone()).await?;
        session
            .receive(
                &runtime,
                json!({"type":"system","subtype":"task_started","session_id":"s",
            "task_id":"b12345678","task_type":"local_bash","is_backgrounded":true,
            "description":"watch logs","run_id":"00abcdef0-01234567"}),
            )
            .await?;
        let offers = session.provider_tasks();
        assert_eq!(offers.len(), 1);
        let request = |id| {
            json!({"type":"control_request","request_id":id,
            "request":{"subtype":"can_use_tool","tool_name":"Read","tool_use_id":id,"input":{}}})
        };
        session.receive(&runtime, request("before")).await?;
        let steer = session
            .steer_active_turn(
                json!("redirect"),
                json!({
                    "expectedTurnId":first["turnId"],"clearPendingPermissions":true
                }),
            )
            .await?;
        assert_eq!(steer["status"], "accepted");
        assert!(session.pending_permissions().is_empty());
        session.receive(&runtime, request("after")).await?;
        assert_eq!(
            session.pending_permissions()[0]["metadata"]["toolUseId"],
            "after"
        );
        session.interrupt().await?;
        assert_eq!(session.provider_tasks(), offers);
        assert!(session.pending_permissions().is_empty());
        let next = session.start_turn(json!("second"), json!({})).await?;
        while events.try_recv().is_ok() {}
        session
            .receive(
                &runtime,
                json!({"type":"assistant","message":{"id":"old",
            "content":[{"type":"text","text":"late reply"}]}}),
            )
            .await?;
        session.receive(&runtime, request("stale")).await?;
        session
            .receive(&runtime, json!({"type":"result","subtype":"success"}))
            .await?;
        assert!(events.try_recv().is_err());
        assert!(session.pending_permissions().is_empty());
        session.receive(&runtime, init).await?;
        session
            .receive(&runtime, json!({"type":"result","subtype":"success"}))
            .await?;
        let completed = events.try_recv()?;
        assert_eq!(completed["type"], "turn_completed");
        assert_eq!(completed["turnId"], next["turnId"]);
        assert_eq!(session.provider_tasks(), offers);
        runtime.close().await
    }

    #[tokio::test]
    async fn claude_interruption_does_not_answer_background_child_permissions() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (session, runtime, _events, _incoming) = control_session(&root, CONTROL_SCRIPT).await?;
        let first = session.start_turn(json!("first"), json!({})).await?;
        for frame in [
            json!({"type":"system","subtype":"init","session_id":"s"}),
            json!({"type":"system","subtype":"task_started","session_id":"s",
                "task_id":"child","task_type":"local_agent","tool_use_id":"task","is_backgrounded":true}),
            json!({"type":"assistant","parent_tool_use_id":"task","message":{"content":[
                {"type":"tool_use","name":"Read","id":"read","input":{}}
            ]}}),
            json!({"type":"control_request","request_id":"approval",
                "request":{"subtype":"can_use_tool","tool_name":"Read","tool_use_id":"read","input":{}}}),
        ] {
            session.receive(&runtime, frame).await?;
        }
        let pending = session.pending_permissions();
        assert_eq!(pending[0]["metadata"]["toolUseId"], "read");
        let child = pending[0]["id"].as_str().unwrap();
        session.receive(&runtime, json!({"type":"control_request","request_id":"main",
            "request":{"subtype":"can_use_tool","tool_name":"Read","tool_use_id":"main","input":{}}})).await?;
        assert_eq!(session.independent_permission_ids(), [child]);
        session
            .steer_active_turn(
                json!("redirect"),
                json!({
                    "expectedTurnId":first["turnId"],"clearPendingPermissions":true
                }),
            )
            .await?;
        assert_eq!(session.pending_permissions(), pending);
        session.interrupt().await?;
        assert_eq!(session.pending_permissions(), pending);
        assert_eq!(session.independent_permission_ids(), [child]);
        session
            .receive(
                &runtime,
                json!({"type":"control_cancel_request","request_id":"approval"}),
            )
            .await?;
        assert!(session.independent_permission_ids().is_empty());
        assert!(session.pending_permissions().is_empty());
        runtime.close().await
    }

    #[tokio::test]
    async fn mcp_elicitation_claude_uses_control_response_and_handles_withdrawal() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (session, runtime, mut events, mut incoming) =
            control_session(&root, CONTROL_SCRIPT).await?;
        let form = json!({"subtype":"elicitation","mcp_server_name":"demo","message":"Choose settings",
            "requested_schema":{"type":"object","required":["email"],"properties":{
                "email":{"type":"string","format":"email"},
                "enabled":{"type":"boolean","default":true}
            }},
            "property_order":["enabled","email"]
        });
        let url = json!({"subtype":"elicitation","mcp_server_name":"demo","message":"Authorize?",
            "mode":"url","elicitation_id":"auth-1","url":"https://example.test/authorize"});
        for (id, input, response, expected) in [
            (
                "form",
                &form,
                json!({"behavior":"allow","selectedActionId":"accept","updatedInput":{"content":{"email":"user@example.test"}}}),
                json!({"action":"accept","content":{"email":"user@example.test"}}),
            ),
            (
                "url-accept",
                &url,
                json!({"behavior":"allow","selectedActionId":"accept"}),
                json!({"action":"accept"}),
            ),
            (
                "url-decline",
                &url,
                json!({"behavior":"deny","selectedActionId":"decline"}),
                json!({"action":"decline"}),
            ),
            (
                "url-cancel",
                &url,
                json!({"behavior":"deny","selectedActionId":"cancel"}),
                json!({"action":"cancel"}),
            ),
        ] {
            let frame = json!({"type":"control_request","request_id":id,"request":input});
            session.receive(&runtime, frame.clone()).await?;
            session.receive(&runtime, frame).await?;
            let event = events.try_recv()?;
            assert_eq!(event["type"], "permission_requested");
            assert_eq!(event["provider"], "custom-claude");
            assert!(
                events.try_recv().is_err(),
                "duplicate control request opened another form"
            );
            let request = &event["request"];
            let public_id = request["id"].as_str().unwrap();
            if id == "form" {
                assert_eq!(request["input"]["questions"][0]["answerKey"], "enabled");
                assert!(session.respond_to_permission(public_id, json!({"behavior":"allow","selectedActionId":"accept","updatedInput":{"content":{"email":false}}})).await.is_err());
            } else {
                assert_eq!(request["input"]["url"], "https://example.test/authorize");
            }
            assert!(
                session
                    .respond_to_permission(public_id, json!({"behavior":"allow"}))
                    .await
                    .is_err()
            );
            runtime
                .request(json!({"subtype":"test/flush"}), Duration::from_secs(3))
                .await?;
            assert!(
                incoming.try_recv().is_err(),
                "requests and invalid answers must not reply"
            );
            session.respond_to_permission(public_id, response).await?;
            runtime
                .request(json!({"subtype":"test/flush"}), Duration::from_secs(3))
                .await?;
            assert_eq!(
                incoming.try_recv()??["frame"],
                json!({"type":"control_response",
                "response":{"request_id":id,"subtype":"success","response":expected}})
            );
            let resolved = events.try_recv()?;
            assert_eq!(resolved["type"], "permission_resolved");
            assert_eq!(resolved["requestId"], public_id);
            assert!(resolved["resolution"].get("updatedInput").is_none());
        }
        session
            .receive(
                &runtime,
                json!({"type":"control_request","request_id":"withdraw","request":url}),
            )
            .await?;
        let pending = events.try_recv()?;
        session
            .receive(
                &runtime,
                json!({"type":"control_cancel_request","request_id":"withdraw"}),
            )
            .await?;
        let resolved = events.try_recv()?;
        assert_eq!(resolved["requestId"], pending["request"]["id"]);
        assert_eq!(resolved["resolution"]["selectedActionId"], "cancel");
        runtime
            .request(json!({"subtype":"test/flush"}), Duration::from_secs(3))
            .await?;
        assert!(
            incoming.try_recv().is_err(),
            "withdrawal must not send another reply"
        );
        assert!(session.pending_permissions().is_empty());
        runtime.close().await
    }

    #[tokio::test]
    async fn failed_plan_mode_change_keeps_permission_pending_for_retry() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cancel = CancellationToken::new();
        let (sink, mut events) = EventSink::channel(16, cancel.child_token());
        let provider = ClaudeProvider::new(ProviderSpec {
            id: "claude".into(),
            family: "claude".into(),
            command: Vec::new(),
            env: BTreeMap::new(),
            options: json!({}),
            defaults: json!({}),
            runtime_settings: json!({}),
            configured_models: Vec::new(),
        });
        let session = provider
            .session(
                json!({"cwd":root.path(),"modeId":"plan"}),
                LaunchContext {
                    agent_id: "permission-test".into(),
                    home: root.path().into(),
                    executable: std::env::current_exe()?,
                    env: BTreeMap::new(),
                    mcp_servers: json!({}),
                    tool_catalog: json!([]),
                    tool_manifest: json!([]),
                    tool_executor: None,
                    cancel: cancel.child_token(),
                },
                json!({}),
                None,
                sink,
            )
            .await?;
        // Reject the real control-channel mode request before any approval reply.
        let script = r#"
while IFS= read -r line; do
    case "$line" in
        *'"type":"control_request"'*)
            id=${line#*'"request_id":"'}
            id=${id%%'"'*}
            printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"Mode change rejected"}}\n' "$id"
            ;;
    esac
done
"#;
        let (runtime, _incoming) = Transport::spawn(
            CommandSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: Some(root.path().into()),
                env: BTreeMap::new(),
                clear_env: true,
            },
            cancel.child_token(),
        )
        .await?;
        let request =
            json!({"id":"plan","kind":"plan","name":"ExitPlanMode","input":{"plan":"Plan"}});
        {
            let mut state = session.state.lock().unwrap();
            state.runtime = Some(runtime.clone());
            state.permissions.insert(
                "plan".into(),
                Permission {
                    request: request.clone(),
                    native_id: "native-plan".into(),
                    elicitation: None,
                },
            );
        }
        for _ in 0..2 {
            let error = session
                .respond_to_permission("plan", json!({"behavior":"allow"}))
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "Mode change rejected");
            assert_eq!(session.pending_permissions(), vec![request.clone()]);
            assert!(events.try_recv().is_err());
        }
        session
            .respond_to_permission("plan", json!({"behavior":"deny"}))
            .await?;
        assert!(session.pending_permissions().is_empty());
        assert_eq!(events.recv().await.unwrap()["type"], "timeline");
        assert_eq!(events.recv().await.unwrap()["type"], "permission_resolved");
        runtime.close().await?;
        Ok(())
    }
}
