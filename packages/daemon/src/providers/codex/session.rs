use super::{
    commands,
    metadata::{Metadata, MetadataCache},
    permissions::{self, PendingPermission},
    projection,
    transport::{RpcError, SessionTransport, Transport},
};
use crate::providers::api::*;
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Mutex as AsyncMutex, Notify};

// A certificate from the old projection cannot attest that history honored moderation.
const HISTORY_PROJECTION_VERSION: u32 = 1;

#[cfg_attr(test, derive(Default))]
pub(super) struct State {
    pub config: Value,
    pub thread: Option<String>,
    pub native_turn: Option<String>,
    pub interrupted: HashSet<String>,
    pub foreground: Option<String>,
    pub client_message: Option<String>,
    pub next_turn: u64,
    pub starting: bool,
    pub cancel_start: bool,
    pub closed: bool,
    pub interactive: bool,
    pub pending: HashMap<String, PendingPermission>,
    pub usage: Option<Value>,
    pub history: Vec<Value>,
    pub history_coverage: crate::providers::api::HistoryCoverage,
    pub rollout_path: Option<PathBuf>,
    pub history_skipped: bool,
    pub async_questions: permissions::AsyncQuestions,
    pub features: Arc<[Value]>,
    pub text: HashMap<String, String>,
    /// Keep message identities (never text) so delayed deltas cannot unhide a reply.
    pub withheld_responses: HashMap<String, &'static str>,
    pub outputs: HashMap<String, String>,
    pub completed: HashSet<String>,
    pub children: HashMap<String, Value>,
    pub orphan_events: HashMap<String, VecDeque<super::events::Notification>>,
    pub child_tools: HashMap<String, Value>,
    pub child_items: HashMap<String, Vec<(String, Value)>>,
    /// Recorded card lines with no native item identity, by call ID; they stay
    /// ahead of the card's item lines. Child threads are never read to rebuild them.
    pub card_logs: HashMap<String, String>,
    pub terminal_commands: HashMap<String, String>,
    pub terminal_pending: HashMap<String, Vec<Value>>,
    pub terminal_seen: HashSet<String>,
    pub terminal_ordinal: u64,
    /// A completed native plan's item ID and text, or a fallback checklist without an item ID.
    pub last_plan: Option<(Option<String>, String)>,
    pub live_items: HashMap<String, super::events::LiveTurnItems>,
    pub assistant_boundary: bool,
    pub manual_compactions: usize,
    pub compactions: HashSet<String>,
    pub completed_compactions: i64,
    pub user_turns: Vec<(String, Option<String>)>,
    pub sandbox: Value,
}
pub(super) struct CodexSession {
    pub spec: ProviderSpec,
    pub client: Arc<SessionTransport>,
    pub sink: EventSink,
    /// Live rows of a child whose in-stream replay is being decided.
    pub holds: ChildRowHold,
    pub state: Mutex<State>,
    self_weak: std::sync::Weak<Self>,
    reconnect_gate: AsyncMutex<()>,
    pub gate: AsyncMutex<()>,
    pub frame_gate: AsyncMutex<()>,
    pub changed: Notify,
    pub skills: Mutex<Option<Arc<[Value]>>>,
    metadata: Mutex<Arc<Metadata>>,
    pub codex_home: PathBuf,
    pub inner: Value,
    pub auto_review: bool,
    pub goals: bool,
    pub rollback: bool,
    pub caps: Value,
    pub usage_key: String,
    pub environment: std::collections::BTreeMap<String, String>,
}
pub(super) fn tiers<'a>(config: &Value, models: &'a [Value]) -> &'a [Value] {
    let selected = match config["model"].as_str().filter(|s| !s.trim().is_empty()) {
        Some(id) => super::model_by_id(models, id),
        None => models
            .iter()
            .find(|m| m["isDefault"] == true)
            .or(models.first()),
    };
    selected
        .and_then(|m| m["serviceTiers"].as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}
fn fast_tier(tiers: &[Value]) -> Option<&str> {
    tiers
        .iter()
        .find(|t| {
            t["name"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("fast"))
        })
        .and_then(|t| t["id"].as_str())
}

fn selected_tier<'a>(config: &'a Value, tiers: &'a [Value]) -> &'a str {
    let values = &config["featureValues"];
    let requested = values["service_tier"]
        .as_str()
        .unwrap_or(if values["fast_mode"] == true {
            "fast"
        } else {
            "default"
        });
    if requested == "default" || tiers.iter().any(|tier| tier["id"] == requested) {
        requested
    } else if requested == "fast" {
        fast_tier(tiers).unwrap_or("default")
    } else {
        "default"
    }
}

pub(super) fn features(config: &Value, models: &[Value], collaboration: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    let tiers = tiers(config, models);
    if !tiers.is_empty() {
        let mut options = vec![json!({"id":"default","label":"Normal","isDefault":true})];
        options.extend(
            tiers
                .iter()
                .map(|t| json!({"id":t["id"],"label":t["name"]})),
        );
        out.push(json!({"type":"select","id":"service_tier","label":"Speed","description":"Choose processing speed. Faster tiers increase usage.","tooltip":"Select speed","icon":"zap","desktopTrigger":"icon","value":selected_tier(config, tiers),"options":options}));
    }
    if collaboration.iter().any(is_plan) {
        out.push(json!({"type":"toggle","id":"plan_mode","label":"Plan","description":"Switch Codex into planning-only collaboration mode","tooltip":"Toggle plan mode","icon":"list-todo","value":config["featureValues"]["plan_mode"]==true}));
    }
    out
}
fn is_plan(v: &Value) -> bool {
    let n = v["name"].as_str().unwrap_or("").to_lowercase();
    n.contains("plan") || n.contains("read")
}
fn normalize_config(config: &mut Value, models: &[Value], resolved: &Value) {
    if config["model"].as_str().is_none_or(|s| s.trim().is_empty()) {
        config["model"] = resolved["model"].clone();
    }
    if config["model"].is_null()
        && let Some(model) = models
            .iter()
            .find(|m| m["isDefault"] == true)
            .or(models.first())
    {
        config["model"] = model["id"].clone();
    }
    if config["thinkingOptionId"]
        .as_str()
        .is_none_or(|s| s.trim().is_empty())
    {
        let selected = config["model"]
            .as_str()
            .and_then(|id| super::model_by_id(models, id))
            .unwrap_or(&Value::Null);
        config["thinkingOptionId"] = json!(super::default_effort(selected, resolved));
    }
    reconcile_tier(config, models);
}
fn reconcile_tier(config: &mut Value, models: &[Value]) {
    if !config["featureValues"].is_object() {
        config["featureValues"] = json!({});
    }
    let tier = selected_tier(config, tiers(config, models));
    if config["featureValues"]["service_tier"] != tier {
        config["featureValues"]["service_tier"] = json!(tier);
    }
    if let Some(values) = config["featureValues"].as_object_mut() {
        values.remove("fast_mode");
    }
}
pub(super) async fn command_list(
    home: &Path,
    cwd: &str,
    skills: Option<&[Value]>,
    goals: bool,
) -> Result<Vec<Value>> {
    let mut list = vec![
        json!({"name":"compact","description":"Summarize conversation to prevent hitting the context limit","argumentHint":"","kind":"command"}),
    ];
    if goals {
        list.push(json!({"name":"goal","description":"Set, pause, resume, or clear the agent's goal","argumentHint":"[<objective>|pause|resume|clear]","kind":"command"}));
    }
    if let Some(skills) = skills {
        list.extend(skills.iter().map(|s|json!({"name":s["name"],"description":s["description"],"argumentHint":"","kind":"skill"})));
    } else {
        list.extend(commands::fallback_skills(home, Path::new(cwd)).await?);
    }
    list.extend(commands::custom_prompts(home).await?);
    list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(list)
}
fn inner_config(spec: &ProviderSpec, config: &Value, context: &LaunchContext) -> Result<Value> {
    let mut inner = config["providerOptions"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    if let Some(custom) = super::custom_config(spec) {
        inner.extend(custom.as_object().unwrap().clone());
    }
    let mut servers = config["mcpServers"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    if let Some(runtime) = context.mcp_servers.as_object() {
        servers.extend(runtime.clone());
    }
    let mut converted = serde_json::Map::new();
    for (name, s) in servers {
        let v = match s["type"].as_str() {
            Some("stdio") => json!({"command":s["command"],"args":s["args"],"env":s["env"]}),
            Some("http" | "sse") => json!({"url":s["url"],"http_headers":s["headers"]}),
            other => bail!("Unsupported Codex MCP transport: {other:?}"),
        };
        converted.insert(name, v);
    }
    let mut grants: HashMap<String, Vec<Value>> = HashMap::new();
    for g in config["toolPolicy"]["preapproved"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let (Some(server), Some(tool)) = (g["server"].as_str(), g["tool"].as_str()) {
            grants.entry(server.into()).or_default().push(json!(tool));
        }
    }
    for (server, tools) in grants {
        let target = converted.entry(server).or_insert_with(|| json!({}));
        let approvals: serde_json::Map<String, Value> = tools
            .iter()
            .filter_map(|t| Some((t.as_str()?.into(), json!({"approval_mode":"approve"}))))
            .collect();
        target["enabled_tools"] = json!(tools);
        target["default_tools_approval_mode"] = json!("prompt");
        target["tools"] = Value::Object(approvals);
    }
    if !converted.is_empty() {
        inner.insert("mcp_servers".into(), Value::Object(converted));
    }
    Ok(Value::Object(inner))
}
impl CodexSession {
    pub async fn open(
        spec: ProviderSpec,
        mut config: Value,
        context: LaunchContext,
        options: Value,
        persistence: Option<Value>,
        sink: EventSink,
        cache: &MetadataCache,
    ) -> Result<Arc<Self>> {
        if !config.is_object() {
            bail!("Codex session config must be an object");
        }
        let mut provider_options = spec.options.as_object().cloned().unwrap_or_default();
        if let Some(overrides) = config["providerOptions"].as_object() {
            provider_options.extend(overrides.clone());
        }
        config["providerOptions"] = Value::Object(provider_options);
        let native = persistence
            .as_ref()
            .and_then(|p| p["nativeHandle"].as_str().or(p["sessionId"].as_str()))
            .map(str::to_owned);
        let history_only = options["purpose"] == "history";
        let v = cache
            .probe(&spec, context.cancel.clone())
            .await
            .ok()
            .and_then(|s| super::version(&s));
        let goals = v.is_some_and(|v| v >= super::GOALS_SINCE);
        let auto_review = v.is_some_and(|v| v >= super::AUTO_REVIEW_SINCE);
        if let Some(mode) = config["modeId"].as_str() {
            // Reading a saved transcript doesn't start a turn with its saved reviewer.
            validate_mode(mode, auto_review || history_only)?;
        }
        let args = server_args(goals);
        let inner = inner_config(&spec, &config, &context)?;
        let (client, receiver) = Transport::spawn(
            super::command(&spec, args, &context.env, None)?,
            context.cancel.clone(),
        )
        .await?;
        let prepared = async {
            let initialized = client.initialize().await?;
            let rollback = initialized["userAgent"]
                .as_str()
                .and_then(super::version)
                .is_none_or(|v| v < (0, 156, 0));
            let discover = async {
                if history_only {
                    return Ok((Arc::new(Metadata::default()), None));
                }
                let cwd = &config["cwd"];
                let discovery = cache
                    .discover(&spec, args, &context.env, cwd, &context.cancel, || {
                        super::metadata::fetch(&client, cwd)
                    })
                    .await?;
                Ok::<_, anyhow::Error>((discovery.metadata.clone(), discovery.skills.clone()))
            };
            let rollout = async {
                let Some(id) = &native else {
                    return Ok(None);
                };
                // updatedAt has second resolution and cannot detect rewinds or
                // same-second edits. Resolve the path alongside discovery, but
                // sample the file revision immediately before checking replay.
                let path = client
                    .request("thread/read", json!({"threadId":id,"includeTurns":false}))
                    .await
                    .ok()
                    .and_then(|reply| {
                        reply["thread"]["path"]
                            .as_str()
                            .filter(|path| Path::new(path).is_absolute())
                            .map(PathBuf::from)
                    });
                Ok(path)
            };
            let ((metadata, skills), revision) = tokio::try_join!(discover, rollout)?;
            if !history_only {
                normalize_config(&mut config, &metadata.models, &metadata.resolved_config);
            }
            let before = if let (Some(id), Some(path)) = (&native, &revision) {
                native_file_revision(path)
                    .await
                    .map(|file| json!({"threadId":id,"file":file,"projectionVersion":HISTORY_PROJECTION_VERSION}))
            } else {
                None
            };
            let saved_turns = if !history_only
                && before
                    .as_ref()
                    .is_some_and(|before| options["historyCheckpoint"]["native"] == *before)
            {
                serde::Deserialize::deserialize(&options["historyCheckpoint"]["userTurns"]).ok()
            } else {
                None
            };
            let skipped = saved_turns.is_some();
            let mut history = if let Some(id) = native.as_ref().filter(|_| !skipped) {
                load_history(client.as_ref(), id, config["cwd"].as_str(), &spec.id).await?
            } else {
                Vec::new()
            };
            let turns = saved_turns.unwrap_or_else(|| user_turns(&history));
            if !skipped && before.is_some() && !has_child_descriptors(&history) {
                let after = if let (Some(id), Some(path)) = (&native, &revision) {
                    native_file_revision(path)
                        .await
                        .map(|file| json!({"threadId":id,"file":file,"projectionVersion":HISTORY_PROJECTION_VERSION}))
                } else {
                    None
                };
                if before == after {
                    history.push(json!({"type":"history_checkpoint",
                        "revision":{"native":before,"userTurns":turns}}));
                }
            }
            Ok((rollback, metadata, skills, history, revision, skipped, turns))
        }
        .await;
        let (rollback, metadata, skills, history, rollout_path, history_skipped, user_turns) =
            match prepared {
                Ok(v) => v,
                Err(e) => {
                    let _ = client.close().await;
                    return Err(e);
                }
            };
        let mut history = history;
        let async_questions = permissions::AsyncQuestions::new(&config["asyncQuestions"]);
        for entry in &mut history {
            if entry["item"]["name"] == "request_user_input_async"
                && let Some(item) = entry["item"]["callId"]
                    .as_str()
                    .and_then(|id| async_questions.timeline(id))
            {
                entry["item"] = item;
            }
        }
        let recorded_cards = card_logs(&options);
        apply_card_logs(&mut history, &recorded_cards);
        let initial_features: Arc<[Value]> =
            features(&config, &metadata.models, &metadata.collaboration).into();
        let mut children = HashMap::new();
        let mut child_items: HashMap<String, Vec<(String, Value)>> = HashMap::new();
        for (index, event) in history.iter().enumerate() {
            if event["type"] != "provider_subagent" {
                break;
            }
            let update = &event["event"];
            let Some(id) = update["id"].as_str() else {
                continue;
            };
            if update["type"] == "upsert" {
                children.insert(id.to_owned(), update.clone());
            } else if update["type"] == "timeline" {
                let item = &update["item"];
                let key = item["messageId"]
                    .as_str()
                    .or(item["callId"].as_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("history-{index}"));
                child_items
                    .entry(id.to_owned())
                    .or_default()
                    .push((key, item.clone()));
            }
        }
        let child_tools = child_tools(&history, &children);
        let card_logs = seed_card_logs(&recorded_cards, &mut child_items);
        let codex_home = super::home(&spec, &context.env);
        let mut environment = spec.env.clone();
        environment.extend(context.env);
        let session = Arc::new_cyclic(|weak| Self {
            spec,
            client: SessionTransport::new(client.clone(), context.cancel.clone()),
            sink,
            self_weak: weak.clone(),
            reconnect_gate: AsyncMutex::new(()),
            state: Mutex::new(State {
                config,
                thread: native,
                native_turn: None,
                interrupted: HashSet::new(),
                foreground: None,
                client_message: None,
                next_turn: 0,
                starting: false,
                cancel_start: false,
                closed: false,
                interactive: !history_only,
                pending: HashMap::new(),
                async_questions,
                features: initial_features,
                usage: None,
                history,
                history_coverage: crate::providers::api::HistoryCoverage::Complete,
                rollout_path,
                history_skipped,
                text: HashMap::new(),
                withheld_responses: HashMap::new(),
                outputs: HashMap::new(),
                completed: HashSet::new(),
                card_logs,
                children,
                orphan_events: HashMap::new(),
                last_plan: None,
                live_items: HashMap::new(),
                child_tools,
                child_items,
                terminal_commands: HashMap::new(),
                terminal_pending: HashMap::new(),
                terminal_seen: HashSet::new(),
                terminal_ordinal: 0,
                assistant_boundary: false,
                manual_compactions: 0,
                compactions: HashSet::new(),
                completed_compactions: 0,
                user_turns,
                sandbox: Value::Null,
            }),
            gate: AsyncMutex::new(()),
            frame_gate: AsyncMutex::new(()),
            holds: ChildRowHold::default(),
            changed: Notify::new(),
            metadata: Mutex::new(metadata),
            skills: Mutex::new(skills),
            codex_home,
            inner,
            auto_review,
            goals,
            rollback,
            caps: super::capabilities(),
            usage_key: uuid::Uuid::new_v4().to_string(),
            environment,
        });
        session.attach_reader(client.clone(), receiver);
        if history_only {
            client.close().await?;
        } else {
            let (thread, config) = {
                let state = session.state.lock().unwrap();
                (state.thread.clone(), state.config.clone())
            };
            if let Some(thread) = thread {
                match resume(&client, &thread, &config, &session.inner).await {
                    Ok(response) => {
                        session.state.lock().unwrap().sandbox = response["sandbox"].clone()
                    }
                    Err(error) => {
                        let _ = session.close().await;
                        return Err(error);
                    }
                }
            }
        }
        Ok(session)
    }
    fn attach_reader(
        &self,
        transport: Arc<Transport>,
        mut receiver: tokio::sync::mpsc::Receiver<Value>,
    ) {
        let weak = self.self_weak.clone();
        tokio::spawn(async move {
            while let Some(message) = receiver.recv().await {
                let Some(session) = weak.upgrade() else {
                    return;
                };
                if !session.client.is_current(&transport) {
                    return;
                }
                if let Err(error) = session.handle_frame(message).await {
                    let turn = {
                        let mut state = session.state.lock().unwrap();
                        state.native_turn = None;
                        state.foreground.take()
                    };
                    if let Some(turn) = turn {
                        let _=session.emit(json!({"type":"turn_failed","turnId":turn,"error":error.to_string()})).await;
                    }
                    let _ = transport.close().await;
                    break;
                }
            }
            if let Some(session) = weak.upgrade()
                && session.client.is_current(&transport)
                && let Some(event) = transport.take_close_event()
                && let Err(error) = session.handle_frame(event).await
            {
                tracing::warn!(%error, "Publishing Codex transport failure failed");
            }
        });
    }
    async fn ensure_connected(&self) -> Result<()> {
        if self.state.lock().unwrap().closed {
            bail!("Codex session is closed")
        }
        if !self.client.is_closed() {
            return Ok(());
        }
        let _connection = self.reconnect_gate.lock().await;
        if !self.client.is_closed() {
            return Ok(());
        }
        let (config, thread, interactive) = {
            let state = self.state.lock().unwrap();
            if state.closed {
                bail!("Codex session is closed")
            }
            (
                state.config.clone(),
                state.thread.clone(),
                state.interactive,
            )
        };
        if !interactive {
            bail!("A history-only Codex session cannot reconnect for interaction")
        }
        if let Some(event) = self.client.current().take_close_event() {
            self.handle_frame(event).await?;
        }
        if self.client.cancel.is_cancelled() {
            bail!("Codex session is closed")
        }
        let (transport, receiver) = Transport::spawn(
            super::command(&self.spec, server_args(self.goals), &self.environment, None)?,
            self.client.cancel.clone(),
        )
        .await?;
        if self.state.lock().unwrap().closed || self.client.cancel.is_cancelled() {
            transport.close().await?;
            bail!("Codex session closed while reconnecting");
        }
        self.client.replace(transport.clone());
        self.attach_reader(transport.clone(), receiver);
        let result: Result<()> = async {
            transport.initialize().await?;
            let discovery = super::metadata::fetch(&transport, &config["cwd"])
                .await?
                .into_value();
            let metadata = discovery.metadata.clone();
            *self.metadata.lock().unwrap() = metadata.clone();
            *self.skills.lock().unwrap() = discovery.skills.clone();
            {
                let mut state = self.state.lock().unwrap();
                normalize_config(
                    &mut state.config,
                    &metadata.models,
                    &metadata.resolved_config,
                );
                state.features =
                    features(&state.config, &metadata.models, &metadata.collaboration).into();
            }
            if let Some(thread) = thread {
                let response = resume(&transport, &thread, &config, &self.inner).await?;
                let mut history = load_history(
                    transport.as_ref(),
                    &thread,
                    config["cwd"].as_str(),
                    &self.spec.id,
                )
                .await?;
                let mut state = self.state.lock().unwrap();
                // Reconnect keeps child items in memory; replay shows the cards as they are.
                let mut logs = HashMap::new();
                for tool in state.child_tools.values() {
                    if let (Some(call), Some(log)) =
                        (tool["callId"].as_str(), tool["detail"]["log"].as_str())
                    {
                        logs.insert(
                            call.to_owned(),
                            CardLog {
                                log: log.to_owned(),
                                entries: tool["metadata"]["subagentLog"].clone(),
                            },
                        );
                    }
                }
                apply_card_logs(&mut history, &logs);
                state.sandbox = response["sandbox"].clone();
                state.user_turns = user_turns(&history);
                state.history = history;
                state.history_coverage = crate::providers::api::HistoryCoverage::Complete;
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            let _ = transport.close().await;
            return Err(error);
        }
        if self.state.lock().unwrap().closed {
            transport.close().await?;
            bail!("Codex session closed while reconnecting")
        }
        Ok(())
    }
    pub(super) async fn emit(&self, mut event: Value) -> Result<()> {
        event["provider"] = json!(self.spec.id);
        if event.get("turnId").is_none()
            && let Some(turn) = self.state.lock().unwrap().foreground.as_deref()
        {
            event["turnId"] = turn.into();
        }
        self.holds.emit(&self.sink, event).await
    }
    async fn ensure_thread(&self) -> Result<String> {
        self.ensure_connected().await?;
        let _gate = self.gate.lock().await;
        let (config, thread, interactive, closed) = {
            let s = self.state.lock().unwrap();
            (s.config.clone(), s.thread.clone(), s.interactive, s.closed)
        };
        if closed {
            bail!("Codex session is closed")
        };
        if !interactive {
            bail!("A history-only Codex session cannot execute turns; resume it for interaction")
        };
        if let Some(id) = thread {
            return Ok(id);
        }
        if !config["model"].is_string() {
            bail!("No models available from Codex app-server")
        }
        let metadata = self.metadata.lock().unwrap().clone();
        let mut params = json!({"model":config["model"],"cwd":config["cwd"],"config":self.inner});
        apply_workflow(
            &mut params,
            &config,
            &metadata.resolved_config,
            &Value::Null,
            false,
        );
        instructions(&mut params, &config);
        let response = self.client.request("thread/start", params).await?;
        let id = response["thread"]["id"]
            .as_str()
            .ok_or_else(|| anyhow!("Codex thread/start did not return thread ID"))?
            .to_owned();
        {
            let mut s = self.state.lock().unwrap();
            s.thread = Some(id.clone());
            s.rollout_path = response["thread"]["path"]
                .as_str()
                .filter(|path| Path::new(path).is_absolute())
                .map(PathBuf::from);
            s.sandbox = response["sandbox"].clone();
            let mode = s.config["modeId"].as_str();
            let approval = s.config["providerOptions"]["approval_policy"]
                .as_str()
                .or(mode.map(|mode| {
                    if mode == "full-access" {
                        "never"
                    } else {
                        "on-request"
                    }
                }));
            let sandbox = s.config["providerOptions"]["sandbox_mode"]
                .as_str()
                .or(mode.map(|mode| match mode {
                    "full-access" => "danger-full-access",
                    "read-only" => "read-only",
                    _ => "workspace-write",
                }));
            if matches!(
                response["approvalsReviewer"].as_str(),
                Some("auto_review" | "guardian_subagent")
            ) && approval == Some("on-request")
                && sandbox == Some("workspace-write")
            {
                s.config["modeId"] = json!("auto-review");
            }
        }
        Ok(id)
    }
    async fn input(&self, prompt: Value) -> Result<Value> {
        let mut invocation = prompt;
        if let Some(text) = invocation.as_str().and_then(|p| p.trim().strip_prefix('/')) {
            let (name, args) = text
                .split_once(char::is_whitespace)
                .map(|(name, args)| (name, args.trim()))
                .unwrap_or((text, ""));
            if !name.is_empty() && !name.contains('/') {
                match self.list_commands().await {
                    Ok(commands) if commands.iter().any(|c| c["name"] == name) => {
                        invocation = json!({"commandName":name,"args":args});
                    }
                    Err(error) => tracing::warn!(%error,"Unable to resolve Codex slash command"),
                    _ => {}
                }
            }
        }
        let skills = self.skills.lock().unwrap().clone();
        let expanded = commands::expand(
            &self.codex_home,
            invocation,
            skills.as_deref().unwrap_or_default(),
        )
        .await?;
        super::input::turn_input(expanded).await
    }
    fn collaboration_mode(&self, config: &Value) -> Option<Value> {
        let metadata = self.metadata.lock().unwrap().clone();
        let plan = config["featureValues"]["plan_mode"] == true;
        let selected = if plan {
            metadata.collaboration.iter().find(|c| is_plan(c))
        } else {
            metadata.collaboration.iter().find(|c| !is_plan(c))
        }?;
        let mut settings = json!({});
        for key in ["model", "reasoning_effort", "developer_instructions"] {
            if !selected[key].is_null() {
                settings[key] = selected[key].clone();
            }
        }
        if !config["model"].is_null() {
            settings["model"] = config["model"].clone();
        }
        if !config["thinkingOptionId"].is_null() {
            settings["reasoning_effort"] = config["thinkingOptionId"].clone();
        }
        let text = [
            selected["developer_instructions"].as_str(),
            config["systemPrompt"].as_str(),
            config["daemonAppendSystemPrompt"].as_str(),
        ]
        .into_iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
        if !text.is_empty() {
            settings["developer_instructions"] = json!(text);
        }
        Some(json!({"mode":selected["mode"].as_str().unwrap_or("code"),"settings":settings}))
    }
}
fn server_args(goals: bool) -> &'static [&'static str] {
    if goals {
        &["app-server", "--enable", "goals"]
    } else {
        &["app-server"]
    }
}

fn validate_mode(mode: &str, auto_review: bool) -> Result<()> {
    // Read-only remains an explicit, non-picker mode.
    if mode != "read-only" && !super::modes(auto_review).available().any(|m| m.id == mode) {
        bail!("Unknown Codex mode: {mode}")
    }
    Ok(())
}
fn instructions(params: &mut Value, config: &Value) {
    let text = [
        config["systemPrompt"].as_str(),
        config["daemonAppendSystemPrompt"].as_str(),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.trim().is_empty())
    .collect::<Vec<_>>()
    .join("\n\n");
    if !text.is_empty() {
        params["developerInstructions"] = json!(text);
    }
}
fn apply_workflow(
    params: &mut Value,
    config: &Value,
    resolved: &Value,
    sandbox: &Value,
    turn: bool,
) {
    let mode = config["modeId"].as_str();
    let full = mode == Some("full-access");
    let native = if full {
        "danger-full-access"
    } else if mode == Some("read-only") {
        "read-only"
    } else {
        "workspace-write"
    };
    if mode.is_some() {
        if config["providerOptions"]["approval_policy"].is_null() {
            params["approvalPolicy"] = json!(if full { "never" } else { "on-request" });
        }
        params["approvalsReviewer"] = json!(if mode == Some("auto-review") {
            "auto_review"
        } else {
            "user"
        });
    }
    let sandbox_type = config["providerOptions"]["sandbox_mode"]
        .as_str()
        .or(mode.map(|_| native));
    if let Some(kind) = sandbox_type {
        if !turn {
            if config["providerOptions"]["sandbox_mode"].is_null() {
                params["sandbox"] = json!(kind);
            }
        } else {
            let kind = match kind {
                "read-only" => "readOnly",
                "danger-full-access" => "dangerFullAccess",
                _ => "workspaceWrite",
            };
            if sandbox["type"] == kind {
                params["sandboxPolicy"] = sandbox.clone();
            } else {
                let mut policy = json!({"type":kind});
                if kind == "workspaceWrite" {
                    for (snake, camel, fallback) in [
                        ("writable_roots", "writableRoots", json!([])),
                        ("network_access", "networkAccess", json!(false)),
                        ("exclude_slash_tmp", "excludeSlashTmp", json!(false)),
                        (
                            "exclude_tmpdir_env_var",
                            "excludeTmpdirEnvVar",
                            json!(false),
                        ),
                    ] {
                        policy[camel] = config["providerOptions"]["sandbox_workspace_write"]
                            .get(snake)
                            .or_else(|| resolved["sandbox_workspace_write"].get(snake))
                            .cloned()
                            .unwrap_or(fallback);
                    }
                }
                params["sandboxPolicy"] = policy;
            }
        }
    }
}
async fn resume(client: &Transport, id: &str, config: &Value, inner: &Value) -> Result<Value> {
    let loaded = client.request("thread/loaded/list", json!({})).await?;
    if loaded["data"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|v| v == id))
    {
        return Ok(json!({}));
    }
    let mut p = json!({"threadId":id,"config":inner,"excludeTurns":true});
    instructions(&mut p, config);
    match client.request("thread/resume", p.clone()).await {
        Ok(value) => Ok(value),
        Err(error)
            if error.to_string()
                == format!(
                    "session {id} is archived. Run `codex unarchive {id}` to unarchive it first."
                ) =>
        {
            match client
                .request("thread/unarchive", json!({"threadId":id}))
                .await
            {
                Ok(_) => {}
                Err(error)
                    if error
                        .to_string()
                        .contains(&format!("no archived rollout found for thread id {id}")) => {}
                Err(error) => return Err(error),
            }
            client.request("thread/resume", p).await
        }
        Err(error) => Err(error),
    }
}
/// One `thread/read` with turns. Parent recovery reads only the parent thread;
/// a child thread is read only when its pane is opened.
#[async_trait]
pub(super) trait ThreadReader: Send + Sync {
    async fn read_thread(&self, id: &str) -> Result<Value>;
}
#[async_trait]
impl ThreadReader for Transport {
    async fn read_thread(&self, id: &str) -> Result<Value> {
        self.request("thread/read", json!({"threadId":id,"includeTurns":true}))
            .await
    }
}
#[async_trait]
impl ThreadReader for SessionTransport {
    async fn read_thread(&self, id: &str) -> Result<Value> {
        self.request("thread/read", json!({"threadId":id,"includeTurns":true}))
            .await
    }
}
async fn read_complete(reader: &dyn ThreadReader, id: &str) -> Result<Value> {
    let reply = reader.read_thread(id).await?;
    let turns = &reply["thread"]["turns"];
    if !turns.is_array()
        || turns
            .as_array()
            .is_some_and(|turns| turns.iter().any(|turn| !turn["items"].is_array()))
    {
        bail!("Codex thread/read returned an incomplete thread")
    }
    Ok(reply)
}
fn materialized(thread: &Value, cwd: Option<&str>) -> Vec<Value> {
    let mut materialize = |data: &str, mime: Option<&str>| {
        crate::providers::prompt::materialize_image(data, mime)
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    };
    projection::history_with_images(thread, cwd, &mut materialize)
}
/// Descriptor-only announcements of the threads `thread` spawned, first sighting
/// first. Their bodies stay unread; `source` lets the opened pane read one.
fn child_descriptors(
    thread: &Value,
    thread_id: &str,
    parent: Option<&str>,
    cwd: Option<&str>,
    provider: &str,
) -> Vec<Value> {
    let mut seen = HashSet::from([thread_id.to_owned()]);
    let mut descriptors = Vec::new();
    for turn in thread["turns"].as_array().into_iter().flatten() {
        for item in turn["items"].as_array().into_iter().flatten() {
            let children = projection::child_threads(item);
            if children.is_empty() {
                continue;
            }
            let Some(tool) = projection::item(item, false, cwd) else {
                continue;
            };
            for child in children {
                if !seen.insert(child.clone()) {
                    continue;
                }
                descriptors.push(
                    json!({"type":"provider_subagent","provider":provider,"event":{
                    "type":"upsert","id":child,
                    "title":tool["detail"]["subAgentType"],
                    "description":tool["detail"]["description"],
                    "status":if tool["status"]=="canceled"{"canceled"}else{"completed"},
                    "toolCallId":tool["callId"],"parentSubagentId":parent,
                    "source":{"threadId":child}}}),
                );
            }
        }
    }
    descriptors
}

// Descriptor-only announcements always precede the projected timeline.
fn has_child_descriptors(history: &[Value]) -> bool {
    history
        .first()
        .is_some_and(|event| event["type"] == "provider_subagent")
}

pub(super) async fn load_history(
    reader: &dyn ThreadReader,
    id: &str,
    cwd: Option<&str>,
    provider: &str,
) -> Result<Vec<Value>> {
    let root = read_complete(reader, id).await?;
    let mut descriptors = child_descriptors(&root["thread"], id, None, cwd, provider);
    let mut history = materialized(&root["thread"], cwd);
    if provider != "codex" {
        for event in &mut history {
            event["provider"] = provider.into();
        }
    }
    if descriptors.is_empty() {
        return Ok(history);
    }
    descriptors.append(&mut history);
    Ok(descriptors)
}

fn user_turns(history: &[Value]) -> Vec<(String, Option<String>)> {
    history
        .iter()
        .filter(|event| event["item"]["type"] == "user_message")
        .filter_map(|event| {
            Some((
                event["item"]["messageId"].as_str()?.to_owned(),
                event["turnId"].as_str().map(str::to_owned),
            ))
        })
        .collect()
}

/// One spawn can own several children. Match each call's first card in one
/// pass rather than searching the entire replay once per child.
pub(super) fn child_tools(
    history: &[Value],
    children: &HashMap<String, Value>,
) -> HashMap<String, Value> {
    let mut pending = HashMap::<_, Vec<_>>::new();
    for (id, child) in children {
        if let Some(call) = child["toolCallId"].as_str() {
            pending.entry(call).or_default().push(id);
        }
    }
    let mut tools = HashMap::with_capacity(children.len());
    for event in history {
        if pending.is_empty() {
            break;
        }
        let item = if event["type"] == "provider_subagent" {
            &event["event"]["item"]
        } else {
            &event["item"]
        };
        if item["type"] == "tool_call"
            && let Some(call) = item["callId"].as_str()
            && let Some(ids) = pending.remove(call)
        {
            for id in ids {
                tools.insert(id.clone(), item.clone());
            }
        }
    }
    tools
}

/// A sub-agent card's activity log as the daemon last recorded it. `entries`
/// (`metadata.subagentLog`) names, in log order, the native child item behind
/// each run of lines, so a resumed item continues in place instead of repeating.
#[derive(Clone)]
pub(super) struct CardLog {
    pub log: String,
    pub entries: Value,
}
/// Recorded card logs by call ID, from resume options. Child threads are not
/// read to rebuild them.
pub(super) fn card_logs(options: &Value) -> HashMap<String, CardLog> {
    options["subagentCardLogs"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(call, log)| {
            let log = log.as_str().filter(|log| !log.is_empty())?;
            Some((
                call.clone(),
                CardLog {
                    log: log.to_owned(),
                    entries: options["subagentCardEntries"][call].clone(),
                },
            ))
        })
        .collect()
}
/// Parent replay maps a sub-agent card without its activity; keep the recorded
/// log and its item identities on the card the daemon reconciles by call ID.
pub(super) fn apply_card_logs(history: &mut [Value], logs: &HashMap<String, CardLog>) {
    if logs.is_empty() {
        return;
    }
    for event in history
        .iter_mut()
        .filter(|event| event["type"] == "timeline")
    {
        let item = &mut event["item"];
        if item["type"] != "tool_call" || item["detail"]["type"] != "sub_agent" {
            continue;
        }
        let Some(card) = item["callId"].as_str().and_then(|call| logs.get(call)) else {
            continue;
        };
        if item["detail"]["log"].as_str().is_none_or(str::is_empty) {
            item["detail"]["log"] = json!(card.log);
            if card.entries.is_array() {
                item["metadata"]["subagentLog"] = card.entries.clone();
            }
        }
    }
}
/// Restores each recorded card as the child items it was built from: a recorded
/// assistant or reasoning item becomes that item again, so its later deltas or
/// final text continue it; any other recorded run of lines stays as written
/// until the same native item replaces it. Lines without an identity (cards
/// recorded before identities were kept) are returned as a fixed prefix.
pub(super) fn seed_card_logs(
    cards: &HashMap<String, CardLog>,
    child_items: &mut HashMap<String, Vec<(String, Value)>>,
) -> HashMap<String, String> {
    let mut prefixes = HashMap::new();
    for (call, card) in cards {
        let lines: Vec<&str> = card.log.split('\n').collect();
        let entries = card.entries.as_array().map(Vec::as_slice).unwrap_or(&[]);
        let counts: Vec<usize> = entries
            .iter()
            .map(|e| e["lines"].as_u64().unwrap_or(0) as usize)
            .collect();
        if entries.is_empty() || counts.contains(&0) || counts.iter().sum::<usize>() != lines.len()
        {
            prefixes.insert(call.clone(), card.log.clone());
            continue;
        }
        let mut prefix = Vec::new();
        let mut next = 0;
        for (entry, count) in entries.iter().zip(counts) {
            let text = lines[next..next + count].join("\n");
            next += count;
            let (Some(child), Some(key)) = (entry["child"].as_str(), entry["key"].as_str()) else {
                prefix.push(text);
                continue;
            };
            let kind = entry["kind"].as_str().unwrap_or("");
            let label = match kind {
                "assistant_message" => Some("[Assistant] "),
                "reasoning" => Some("[Thought] "),
                _ => None,
            };
            let item = match label.and_then(|label| text.strip_prefix(label)) {
                Some(raw) => {
                    let raw = format!("{raw}{}", entry["trailing"].as_str().unwrap_or(""));
                    let mut item = json!({"type":kind,"text":raw,"recorded":true});
                    if kind == "assistant_message" {
                        item["messageId"] = json!(key);
                    }
                    item
                }
                None => json!({"type":"recorded","text":text,"recorded":true}),
            };
            child_items
                .entry(child.to_owned())
                .or_default()
                .push((key.to_owned(), item));
        }
        if !prefix.is_empty() {
            prefixes.insert(call.clone(), prefix.join("\n"));
        }
    }
    prefixes
}
/// The opened child's rows plus descriptors for the threads it spawned.
/// With an attached live stream, omit growing turns whose older snapshot could
/// truncate live text. A cold read includes them because it has no other writer.
/// Either kind of unfinished snapshot remains unverified.
pub(super) async fn subagent_history(
    reader: &dyn ThreadReader,
    request: &SubagentHistoryRequest,
    provider: &str,
    live_stream_attached: bool,
) -> Result<(Vec<Value>, HistoryCoverage)> {
    let thread = request.source["threadId"]
        .as_str()
        .unwrap_or(&request.child_id);
    let mut reply = read_complete(reader, thread).await?;
    let cwd = request.config["cwd"].as_str();
    let mut events = child_descriptors(
        &reply["thread"],
        thread,
        Some(request.child_id.as_str()),
        cwd,
        provider,
    );
    let running =
        |turn: &Value| matches!(turn["status"].as_str(), Some("inProgress" | "in_progress"));
    let mut coverage = HistoryCoverage::Complete;
    if let Some(turns) = reply["thread"]["turns"].as_array_mut()
        && turns.iter().any(running)
    {
        coverage = HistoryCoverage::Unverified;
        if live_stream_attached {
            turns.retain(|turn| !running(turn));
        }
    }
    let history = materialized(&reply["thread"], cwd);
    events.reserve(history.len());
    for mut entry in history {
        events.push(subagent_row(
            provider,
            &request.child_id,
            entry["item"].take(),
            entry.get("timestamp"),
            coverage,
        ));
    }
    Ok((events, coverage))
}
/// A live parent's app-server keeps publishing the child's rows, so its replay
/// goes in-stream: the rows are held from before the read until the daemon has
/// decided. The snapshot holds only finished turns, whose items are final, so
/// once it is applied any held row of an item it contains (a late delta or
/// completion still in the frame queue) is already covered and is dropped; rows
/// of a turn still in progress continue. A cold parent has no live rows; it gets
/// a history-only app-server for this one read. Other sessions are untouched.
pub(super) async fn stream_subagent_history(
    spec: &ProviderSpec,
    sessions: &[Arc<CodexSession>],
    request: SubagentHistoryRequest,
    context: LaunchContext,
    sink: EventSink,
) -> Result<SubagentHistory> {
    let parent = request.persistence["nativeHandle"]
        .as_str()
        .or(request.persistence["sessionId"].as_str());
    let live = sessions.iter().find(|session| {
        let state = session.state.lock().unwrap();
        !state.closed && state.thread.as_deref() == parent && !session.client.is_closed()
    });
    let (mut events, read) = match live {
        Some(session) => {
            fn identity(item: &Value) -> Option<&str> {
                item["messageId"]
                    .as_str()
                    .or_else(|| item["callId"].as_str())
            }
            let read = subagent_history(session.client.as_ref(), &request, &spec.id, true);
            // One applied snapshot can cover many held deltas for the same item.
            let covered = std::sync::OnceLock::<HashSet<String>>::new();
            return session
                .holds
                .publish_replay(&request, &spec.id, &session.sink, read, |item, snapshot| {
                    identity(item).is_some_and(|id| {
                        covered
                            .get_or_init(|| {
                                snapshot
                                    .iter()
                                    .filter_map(identity)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .contains(id)
                    })
                })
                .await;
        }
        None => {
            let (client, mut frames) = Transport::spawn(
                super::command(spec, &["app-server"], &context.env, None)?,
                context.cancel.clone(),
            )
            .await?;
            let weak = Arc::downgrade(&client);
            tokio::spawn(async move {
                while let Some(frame) = frames.recv().await {
                    let Some(client) = weak.upgrade() else { break };
                    if frame.get("id").is_some() {
                        let _ = client
                            .reject(frame["id"].clone(), "No interactive session is attached")
                            .await;
                    }
                }
            });
            let result = async {
                client.initialize().await?;
                subagent_history(client.as_ref(), &request, &spec.id, false).await
            }
            .await;
            let closed = client.close().await;
            let events = result?;
            closed?;
            events
        }
    };
    let coverage = request.settle(&mut events, read);
    for event in events {
        sink.emit(event).await?;
    }
    Ok(SubagentHistory::Replayed(coverage))
}
#[async_trait]
impl AgentSession for CodexSession {
    fn provider(&self) -> &str {
        &self.spec.id
    }
    fn native_id(&self) -> Option<String> {
        self.state.lock().unwrap().thread.clone()
    }
    fn capabilities(&self) -> &Value {
        &self.caps
    }
    fn features(&self) -> Arc<[Value]> {
        self.state.lock().unwrap().features.clone()
    }
    fn initial_timeline(&self) -> &[Value] {
        &[]
    }
    fn describe_persistence(&self) -> Option<Value> {
        let s = self.state.lock().unwrap();
        let id = s.thread.as_ref()?;
        let mut metadata = s.config.as_object()?.clone();
        metadata.remove("daemonAppendSystemPrompt");
        metadata.insert("asyncQuestions".into(), s.async_questions.serialize());
        metadata.insert("threadId".into(), json!(id));
        metadata.insert("provider".into(), json!(self.spec.id));
        Some(json!({"provider":self.spec.id,"sessionId":id,"nativeHandle":id,"metadata":metadata}))
    }
    fn pending_permissions(&self) -> Vec<Value> {
        let s = self.state.lock().unwrap();
        let mut result: Vec<Value> = s.pending.values().map(|p| p.request.clone()).collect();
        result.extend(s.async_questions.pending(&self.spec.id));
        result
    }
    fn independent_permission_ids(&self) -> Vec<String> {
        if self.client.is_closed() {
            return Vec::new();
        }
        let s = self.state.lock().unwrap();
        s.pending
            .values()
            .filter(|pending| s.live_child_turn(&pending.params))
            .map(|pending| pending.id.clone())
            .collect()
    }
    fn usage_session(&self) -> Option<Value> {
        let s = self.state.lock().unwrap();
        if s.closed {
            return None;
        }
        Some(
            json!({"provider":self.spec.id,"model":s.config["model"],"env":self.environment,"sessionKey":self.usage_key}),
        )
    }
    async fn start_turn(&self, prompt: Value, options: Value) -> Result<Value> {
        {
            let mut s = self.state.lock().unwrap();
            if s.foreground.is_some() || s.starting {
                bail!("A foreground turn is already active")
            }
            s.starting = true;
            s.cancel_start = false;
        }
        let result=async{
            let plans:Vec<_>=self.state.lock().unwrap().pending.iter().filter(|(_,p)|p.method=="plan").map(|(id,_)|id.clone()).collect();for id in plans{self.respond_to_permission(&id,json!({"behavior":"deny","message":"Dismissed by a new prompt"})).await?;}
            let thread=self.ensure_thread().await?;let input=self.input(prompt).await?;
            self.state.lock().unwrap().client_message=options["clientMessageId"].as_str().map(str::to_owned);
            let metadata=self.metadata.lock().unwrap().clone();
            let(mut params,turn)={
                let mut s=self.state.lock().unwrap();
                if s.cancel_start{bail!("Codex turn start was interrupted before reaching Codex")}
                let turn=format!("codex-turn-{}",s.next_turn);s.next_turn+=1;
                s.foreground=Some(turn.clone());s.native_turn=None;
                let mut p=json!({"threadId":thread,"input":null,
                    "serviceTier":s.config["featureValues"]["service_tier"].as_str().unwrap_or("default"),
                    "config":self.inner});
                p["input"] = input;
                for(src,dst)in[("model","model"),("thinkingOptionId","effort"),("cwd","cwd")]{
                    if !s.config[src].is_null(){p[dst]=s.config[src].clone();}
                }
                apply_workflow(&mut p,&s.config,&metadata.resolved_config,&s.sandbox,true);
                instructions(&mut p,&s.config);
                if let Some(collab)=self.collaboration_mode(&s.config){p["collaborationMode"]=collab;}
                (p,turn)
            };
            if !options["outputSchema"].is_null(){params["outputSchema"]=super::input::output_schema(&options["outputSchema"])?;}
            let reply = self.client.request_timeout("turn/start", params, Duration::from_secs(90)).await?;
            // RPC responses can overtake turn/started on the notification reader.
            let mut s = self.state.lock().unwrap();
            if s.foreground.as_ref() == Some(&turn) && s.native_turn.is_none() {
                s.native_turn = reply["turn"]["id"].as_str().map(str::to_owned);
            }
            Ok(json!({"turnId":turn}))
        }.await;
        {
            let mut s = self.state.lock().unwrap();
            s.starting = false;
            if result.is_err() {
                s.foreground = None;
                s.native_turn = None;
            }
        }
        self.changed.notify_waiters();
        result
    }
    async fn steer_active_turn(&self, prompt: Value, options: Value) -> Result<Value> {
        let (thread, native, foreground) = {
            let s = self.state.lock().unwrap();
            match (&s.thread, &s.native_turn, &s.foreground) {
                (Some(t), Some(n), Some(f)) if options["expectedTurnId"] == *f => {
                    (t.clone(), n.clone(), f.clone())
                }
                _ => return Ok(json!({"status":"unavailable"})),
            }
        };
        if let Some(text) = prompt.as_str()
            && text.trim_start().starts_with('/')
        {
            let name = text
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_start_matches('/');
            if self
                .list_commands()
                .await?
                .iter()
                .any(|c| c["name"] == name)
            {
                return Ok(json!({"status":"unavailable"}));
            }
        }
        let input = super::input::turn_input(prompt).await?;
        let permissions = {
            let s = self.state.lock().unwrap();
            if s.thread.as_ref() != Some(&thread)
                || s.native_turn.as_ref() != Some(&native)
                || s.foreground.as_ref() != Some(&foreground)
            {
                return Ok(json!({"status":"unavailable"}));
            }
            if options["clearPendingPermissions"] == true {
                s.pending
                    .values()
                    .filter(|p| p.params["threadId"] == thread && p.params["turnId"] == native)
                    .map(|p| (p.id.clone(), p.native_id.clone()))
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            }
        };
        let mut p = json!({"threadId":thread,"expectedTurnId":native});
        p["input"] = input;
        if options["clientMessageId"].is_string() {
            p["clientUserMessageId"] = options["clientMessageId"].clone();
        }
        let result = self
            .client
            .request_timeout("turn/steer", p, Duration::from_secs(90))
            .await;
        let reply = match result {
            Ok(value) => value,
            Err(error)
                if error
                    .downcast_ref::<RpcError>()
                    .is_some_and(RpcError::definitive_steer_rejection) =>
            {
                return Ok(json!({"status":"unavailable"}));
            }
            Err(error) => return Err(error),
        };
        if reply["turnId"].as_str().or(reply["turn"]["id"].as_str()) != Some(&native) {
            bail!("Codex returned an invalid steer acknowledgement")
        }
        // The steer is already accepted. A later question, including one from
        // a different thread, is not answered by this message.
        for (id, request) in permissions {
            {
                let s = self.state.lock().unwrap();
                if s.foreground.as_ref() != Some(&foreground)
                    || s.native_turn.as_ref() != Some(&native)
                {
                    break;
                }
                if s.pending.get(&id).is_none_or(|p| p.native_id != request) {
                    continue;
                }
            }
            if let Err(error) = self.respond_to_permission(&id, json!({
                "behavior":"deny","message":"The user answered with a message instead of approving. Their message follows."
            })).await {
                self.emit(json!({"type":"timeline","turnId":foreground,
                    "item":projection::notice("warning", &format!("Could not dismiss Codex permission: {error}"))})).await?;
            }
        }
        Ok(json!({"status":"accepted"}))
    }
    async fn stream_history(
        &self,
        sink: EventSink,
    ) -> Result<crate::providers::api::HistoryCoverage> {
        let skipped = {
            let mut state = self.state.lock().unwrap();
            std::mem::take(&mut state.history_skipped)
        };
        if skipped {
            let (id, cwd) = {
                let state = self.state.lock().unwrap();
                (
                    state.thread.clone(),
                    state.config["cwd"].as_str().map(str::to_owned),
                )
            };
            if let Some(id) = id {
                let before = self.history_revision().await;
                let mut history =
                    load_history(self.client.as_ref(), &id, cwd.as_deref(), &self.spec.id).await?;
                let turns = user_turns(&history);
                self.state.lock().unwrap().user_turns = turns;
                let after = self.history_revision().await;
                if !has_child_descriptors(&history)
                    && before
                        .as_ref()
                        .zip(after.as_ref())
                        .is_some_and(|(before, after)| before["native"] == after["native"])
                {
                    history.push(json!({"type":"history_checkpoint","revision":after}));
                }
                let mut state = self.state.lock().unwrap();
                state.history = history;
                state.history_coverage = HistoryCoverage::Complete;
            }
        }
        let (history, coverage) = {
            let mut state = self.state.lock().unwrap();
            let history = std::mem::take(&mut state.history);
            let coverage = std::mem::replace(
                &mut state.history_coverage,
                crate::providers::api::HistoryCoverage::Unverified,
            );
            (history, coverage)
        };
        for e in history {
            sink.emit(e).await?;
        }
        Ok(coverage)
    }
    async fn history_revision(&self) -> Option<Value> {
        let (id, path, turns) = {
            let state = self.state.lock().unwrap();
            if !state.children.is_empty() {
                return None;
            }
            (
                state.thread.clone()?,
                state.rollout_path.clone()?,
                state.user_turns.clone(),
            )
        };
        let file = native_file_revision(&path).await?;
        Some(
            json!({"native":{"threadId":id,"file":file,"projectionVersion":HISTORY_PROJECTION_VERSION},"userTurns":turns}),
        )
    }
    async fn runtime_info(&self) -> Result<Value> {
        let interactive = self.state.lock().unwrap().interactive;
        if interactive {
            self.ensure_thread().await?;
        }
        let s = self.state.lock().unwrap();
        let mut info = json!({"provider":self.spec.id,"sessionId":s.thread,"model":s.config["model"],
            "thinkingOptionId":s.config["thinkingOptionId"],
            "modeId":s.config["modeId"].as_str().unwrap_or(super::USER_REVIEW_MODE),
            "features":s.features
        });
        if let Some(mode) = self.collaboration_mode(&s.config) {
            info["extra"] = json!({"collaborationMode":mode["mode"]});
        }
        Ok(info)
    }
    async fn available_modes(&self) -> Result<Vec<Value>> {
        Ok(super::modes(self.auto_review).session_modes())
    }
    async fn current_mode(&self) -> Result<Option<String>> {
        Ok(Some(
            self.state.lock().unwrap().config["modeId"]
                .as_str()
                .unwrap_or(super::USER_REVIEW_MODE)
                .into(),
        ))
    }
    async fn set_mode(&self, mode: &str) -> Result<Option<Value>> {
        validate_mode(mode, self.auto_review)?;
        let mut s = self.state.lock().unwrap();
        s.config["modeId"] = json!(mode);
        Ok(next_turn_notice(s.foreground.is_some(), "mode"))
    }
    async fn respond_to_permission(&self, id: &str, response: Value) -> Result<Option<Value>> {
        let asynchronous = {
            let s = self.state.lock().unwrap();
            if s.async_questions.has_pending(id) {
                Some((
                    s.async_questions.prepare_response(id, &response)?,
                    s.foreground.clone(),
                ))
            } else {
                None
            }
        };
        if let Some((prepared, foreground)) = asynchronous {
            let mut follow_up = prepared.prompt.clone();
            if let (Some(prompt), Some(turn)) = (&prepared.prompt, foreground) {
                let admission = self
                    .steer_active_turn(
                        json!(prompt),
                        json!({
                            "expectedTurnId":turn,"clientMessageId":uuid::Uuid::new_v4().to_string()
                        }),
                    )
                    .await?;
                if admission["status"] != "accepted" {
                    bail!("The active Codex turn changed. Retry sending your answer.");
                }
                follow_up = None;
            }
            let item = self
                .state
                .lock()
                .unwrap()
                .async_questions
                .complete(prepared)?;
            self.emit(json!({"type":"timeline","item":item})).await?;
            self.emit(json!({"type":"permission_resolved","requestId":id,"resolution":response}))
                .await?;
            return Ok(follow_up.map(|prompt| json!({"followUpPrompt":prompt})));
        }
        // A serverRequest/resolved notification can overtake the reply write.
        // Serialize its withdrawal with claiming the request on this path.
        let _frames = self.frame_gate.lock().await;
        let pending = {
            let s = self.state.lock().unwrap();
            s.pending
                .get(id)
                .cloned()
                .ok_or_else(|| anyhow!("No pending Codex permission request '{id}'"))?
        };
        if let Some(elicitation) = &pending.elicitation {
            let answer = elicitation.answer(&response)?;
            let resolution = answer.resolution();
            let native = pending
                .native_id
                .ok_or_else(|| anyhow!("Missing Codex MCP request ID"))?;
            self.state
                .lock()
                .unwrap()
                .pending
                .remove(id)
                .ok_or_else(|| {
                    anyhow!("Codex MCP request '{id}' was already resolved or canceled")
                })?;
            if let Err(error) = self.client.reply(native, answer.native(true)).await {
                let _ = self.emit(json!({"type":"permission_resolved","requestId":id,
                    "resolution":{"behavior":"deny","message":"MCP response delivery could not be confirmed"}})).await;
                return Err(error);
            }
            self.emit(json!({"type":"permission_resolved","requestId":id,"resolution":resolution}))
                .await?;
            return Ok(None);
        }
        let result = permissions::reply(&pending, &response)?;
        if let Some(native) = pending.native_id.clone() {
            self.client.reply(native, result.clone()).await?;
        }
        self.state.lock().unwrap().pending.remove(id);
        if pending.method == "plan" {
            let allow = response["behavior"] == "allow";
            let mut event = json!({"type":"timeline","item":permissions::plan_timeline(
                &pending,Some(if allow{"approved"}else{"rejected"})
            )});
            if let Some(turn) = pending.params["turnId"].as_str() {
                event["turnId"] = json!(turn);
            }
            self.emit(event).await?;
            if allow {
                let mut s = self.state.lock().unwrap();
                s.config["featureValues"]["plan_mode"] = json!(false);
                let metadata = self.metadata.lock().unwrap().clone();
                s.features = features(&s.config, &metadata.models, &metadata.collaboration).into();
            }
        } else if matches!(
            pending.method.as_str(),
            "item/tool/requestUserInput" | "tool/requestUserInput"
        ) {
            self.emit(json!({"type":"timeline","item":permissions::question_timeline(&pending,Some(&response))?})).await?;
        } else if response["behavior"] == "deny" && pending.request["kind"] == "tool" {
            let name = match pending.request["name"].as_str() {
                Some("CodexBash") => "shell",
                Some("CodexFileChange") => "apply_patch",
                Some(name) => name,
                None => "tool",
            };
            self.emit(json!({"type":"timeline","item":{
                "type":"tool_call","callId":id,"name":name,"status":"failed",
                "error":{"message":response["message"].as_str().unwrap_or("Permission denied")},
                "detail":pending.request.get("detail").cloned().unwrap_or_else(||json!({
                    "type":"unknown","input":pending.request["input"],"output":null
                })),
                "metadata":{"permissionRequestId":id,"denied":true}
            }}))
            .await?;
        }
        self.emit(json!({"type":"permission_resolved","requestId":id,"resolution":response}))
            .await?;
        Ok((pending.method == "plan" && response["behavior"] == "allow").then_some(result))
    }
    async fn interrupt(&self) -> Result<()> {
        loop {
            let notified = self.changed.notified();
            let ready = {
                let mut s = self.state.lock().unwrap();
                if s.starting {
                    s.cancel_start = true;
                    None
                } else if s.foreground.is_none() && s.native_turn.is_none() {
                    return Ok(());
                } else {
                    match (&s.thread, &s.native_turn) {
                        (Some(t), Some(n)) => Some((t.clone(), n.clone(), s.foreground.clone())),
                        _ => None,
                    }
                }
            };
            if let Some((thread, native, foreground)) = ready {
                let result = self
                    .client
                    .request_timeout(
                        "turn/interrupt",
                        json!({"threadId":thread,"turnId":native}),
                        Duration::from_secs(2),
                    )
                    .await;
                // An acknowledged interrupt need not be followed by a terminal
                // notification. Settle only the run that the RPC targeted.
                let _frames = self.frame_gate.lock().await;
                let mut events = Vec::new();
                {
                    let mut s = self.state.lock().unwrap();
                    if s.foreground != foreground || s.native_turn.as_ref() != Some(&native) {
                        return Ok(());
                    }
                    if let Err(error) = result
                        && !error
                            .downcast_ref::<RpcError>()
                            .is_some_and(RpcError::already_idle_interrupt)
                    {
                        return Err(error);
                    }
                    s.cancel_foreground(&self.spec.id, &mut events)?;
                }
                self.changed.notify_waiters();
                for event in events {
                    self.emit(event).await?;
                }
                return Ok(());
            }
            tokio::select! {_=notified=>{},_=self.client.cancel.cancelled()=>bail!("Codex disconnected before active turn identification")}
        }
    }
    async fn close(&self) -> Result<()> {
        let pending = {
            let mut s = self.state.lock().unwrap();
            if s.closed {
                return Ok(());
            }
            s.closed = true;
            s.foreground = None;
            s.native_turn = None;
            std::mem::take(&mut s.pending)
        };
        self.changed.notify_waiters();
        for (_, pending) in pending {
            if pending.method == "plan" {
                let mut event = json!({"type":"timeline","item":permissions::plan_timeline(&pending,Some("canceled"))});
                if let Some(turn) = pending.params["turnId"].as_str() {
                    event["turnId"] = json!(turn);
                }
                let _ = self.emit(event).await;
            }
            if let Some(id) = pending.native_id.clone() {
                let _ = self.client.reply(id, permissions::deny(&pending)).await;
            }
        }
        self.client.close().await
    }
    async fn list_commands(&self) -> Result<Vec<Value>> {
        let (cwd, interactive) = {
            let state = self.state.lock().unwrap();
            (
                state.config["cwd"].as_str().unwrap_or(".").to_owned(),
                state.interactive,
            )
        };
        if interactive {
            self.ensure_connected().await?;
        }
        let native = self
            .client
            .request("skills/list", json!({"cwds":[cwd]}))
            .await;
        let skills = match native {
            Ok(value) => Some(
                value["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|value| value["skills"].as_array().into_iter().flatten())
                    .filter(|skill| skill["enabled"] != false)
                    .cloned()
                    .collect::<Arc<[_]>>(),
            ),
            Err(_) => None,
        };
        *self.skills.lock().unwrap() = skills.clone();
        command_list(&self.codex_home, &cwd, skills.as_deref(), self.goals).await
    }
    async fn set_model(&self, model: Option<&str>) -> Result<()> {
        let metadata = self.metadata.lock().unwrap().clone();
        let changed = {
            let mut s = self.state.lock().unwrap();
            s.config["model"] = json!(model);
            let needs_default = s.config["thinkingOptionId"]
                .as_str()
                .is_none_or(|id| id.trim().is_empty());
            normalize_config(&mut s.config, &metadata.models, &metadata.resolved_config);
            s.features = features(&s.config, &metadata.models, &metadata.collaboration).into();
            if needs_default {
                s.config["thinkingOptionId"].as_str().map(Value::from)
            } else if let Some(model) = s.config["model"]
                .as_str()
                .and_then(|id| super::model_by_id(&metadata.models, id))
                && let Some(effort) = s.config["thinkingOptionId"].as_str()
                && !super::supports_effort(model, effort)
            {
                let next = json!(super::default_effort(model, &metadata.resolved_config));
                s.config["thinkingOptionId"] = next.clone();
                Some(next)
            } else {
                None
            }
        };
        if let Some(effort) = changed {
            self.emit(json!({"type":"thinking_option_changed","thinkingOptionId":effort}))
                .await?;
        }
        Ok(())
    }
    async fn set_thinking_option(&self, option: Option<&str>) -> Result<Option<Value>> {
        let mut s = self.state.lock().unwrap();
        s.config["thinkingOptionId"] = json!(option.map(str::trim).filter(|s| !s.is_empty()));
        Ok(next_turn_notice(s.foreground.is_some(), "thinking"))
    }
    async fn set_feature(&self, feature: &str, value: Value) -> Result<()> {
        let metadata = self.metadata.lock().unwrap().clone();
        let mut s = self.state.lock().unwrap();
        match feature {
            "plan_mode" => {
                if value == true && !metadata.collaboration.iter().any(is_plan) {
                    bail!("Codex planning collaboration mode is unavailable")
                }
                s.config["featureValues"]["plan_mode"] = json!(value == true);
            }
            "service_tier" | "fast_mode" => {
                let tiers = tiers(&s.config, &metadata.models);
                let tier = if feature == "fast_mode" {
                    if value == true {
                        fast_tier(tiers).ok_or_else(|| {
                            anyhow!("Codex fast mode is unavailable for the selected model")
                        })?
                    } else {
                        "default"
                    }
                } else {
                    value
                        .as_str()
                        .ok_or_else(|| anyhow!("Codex speed must be a string"))?
                };
                if tier != "default" && !tiers.iter().any(|t| t["id"] == tier) {
                    bail!("Codex speed '{tier}' is unavailable for the selected model")
                }
                s.config["featureValues"]["service_tier"] = json!(tier);
            }
            _ => bail!("Unknown Codex feature: {feature}"),
        }
        s.features = features(&s.config, &metadata.models, &metadata.collaboration).into();
        Ok(())
    }
    async fn rewind(&self, target: RewindTarget, message_id: &str) -> Result<()> {
        if target != RewindTarget::Conversation {
            bail!("Codex supports conversation rewind only; file changes are not reverted")
        }
        let thread = self.ensure_thread().await?;
        let (config, index, count, turn) = {
            let s = self.state.lock().unwrap();
            if s.foreground.is_some() {
                bail!("Cannot rewind an active Codex turn")
            }
            let (index, (_, turn)) = s
                .user_turns
                .iter()
                .enumerate()
                .find(|(_, v)| v.0 == message_id)
                .ok_or_else(|| anyhow!("Codex could not find user message '{message_id}'"))?;
            (s.config.clone(), index, s.user_turns.len(), turn.clone())
        };
        let mut params = json!({"threadId":thread,"cwd":config["cwd"],"model":config["model"],"serviceTier":config["featureValues"]["service_tier"],"config":self.inner,"excludeTurns":false,"persistExtendedHistory":true});
        let history_mode = if self.rollback {
            let meta = self
                .client
                .request(
                    "thread/read",
                    json!({"threadId":thread,"includeTurns":false}),
                )
                .await?;
            match meta["thread"]["historyMode"].as_str() {
                None | Some("legacy") => "legacy",
                Some("paginated") => "paginated",
                Some(other) => bail!("Unknown Codex history mode: {other}"),
            }
        } else {
            "paginated"
        };
        if history_mode == "paginated" {
            params["beforeTurnId"] = json!(
                turn.ok_or_else(|| anyhow!("Codex could not identify the target provider turn"))?
            );
        }
        let forked = self.client.request("thread/fork", params).await?;
        let mut id = forked["thread"]["id"]
            .as_str()
            .ok_or_else(|| anyhow!("Codex fork returned no thread ID"))?
            .to_owned();
        if history_mode == "legacy" {
            let rolled = self
                .client
                .request(
                    "thread/rollback",
                    json!({"threadId":id,"numTurns":count-index}),
                )
                .await?;
            id = rolled["thread"]["id"]
                .as_str()
                .ok_or_else(|| anyhow!("Codex rollback returned no thread ID"))?
                .into();
        }
        let history = load_history(
            self.client.current().as_ref(),
            &id,
            config["cwd"].as_str(),
            &self.spec.id,
        )
        .await?;
        let removed = {
            let mut s = self.state.lock().unwrap();
            s.thread = Some(id);
            s.user_turns = user_turns(&history);
            let retained = history
                .iter()
                .filter_map(|e| e["item"]["callId"].as_str().map(str::to_owned))
                .collect();
            let removed = s.async_questions.retain(&retained);
            s.history = history;
            s.history_coverage = crate::providers::api::HistoryCoverage::Complete;
            removed
        };
        for request_id in removed {
            self.emit(json!({"type":"permission_resolved","requestId":request_id,
                "resolution":{"behavior":"deny","message":"Removed by conversation rewind"}}))
                .await?;
        }
        Ok(())
    }
    fn prepare_out_of_band(
        self: Arc<Self>,
        prompt: &Value,
    ) -> Option<futures_util::future::BoxFuture<'static, Result<()>>> {
        let text = prompt.as_str()?;
        let text = text.trim();
        let (command, args) = text
            .split_once(char::is_whitespace)
            .map(|(a, b)| (a, b.trim()))
            .unwrap_or((text, ""));
        if command != "/compact" && (command != "/goal" || !self.goals) {
            return None;
        }
        let compact = command == "/compact";
        let args = args.to_owned();
        Some(Box::pin(async move {
            let thread = self.ensure_thread().await?;
            if compact {
                self.state.lock().unwrap().manual_compactions += 1;
                if let Err(e) = self
                    .client
                    .request("thread/compact/start", json!({"threadId":thread}))
                    .await
                {
                    let mut s = self.state.lock().unwrap();
                    s.manual_compactions = s.manual_compactions.saturating_sub(1);
                    return Err(e);
                }
                return Ok(());
            }
            let message = match args.as_str() {
                "" => "Usage: /goal <objective>|pause|resume|clear".into(),
                "clear" => {
                    self.client
                        .request("thread/goal/clear", json!({"threadId":thread}))
                        .await?;
                    "Goal cleared.".into()
                }
                "pause" | "resume" => {
                    self.client.request("thread/goal/set",json!({"threadId":thread,"status":if args=="pause"{"paused"}else{"active"}})).await?;
                    if args == "pause" {
                        "Goal paused.".into()
                    } else {
                        "Goal resumed.".into()
                    }
                }
                objective => {
                    self.client
                        .request(
                            "thread/goal/set",
                            json!({"threadId":thread,"objective":objective,"status":"active"}),
                        )
                        .await?;
                    format!("Goal set: {objective}")
                }
            };
            self.emit(json!({"type":"timeline","item":{"type":"assistant_message","text":format!("{message}\n\n")}})).await?;
            Ok(())
        }))
    }
}
fn next_turn_notice(active: bool, setting: &str) -> Option<Value> {
    active.then(|| {
        json!({"type":"warning","message":if setting=="mode"{
        "Permission mode applies next turn"
    }else{"Thinking level applies next turn"}})
    })
}
impl Drop for CodexSession {
    fn drop(&mut self) {
        self.client.cancel.cancel();
        self.client.current().cancel.cancel();
    }
}
