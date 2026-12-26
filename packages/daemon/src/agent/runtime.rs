use super::*;
use crate::providers::pi_omp::extension_ui;

impl AgentManager {
    fn launch_config(&self, mut config: Value) -> Result<Value> {
        object(&mut config).remove("daemonAppendSystemPrompt");
        if let Some(prompt) = self
            .app()?
            .config
            .snapshot()
            .get("appendSystemPrompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            config["daemonAppendSystemPrompt"] = json!(prompt);
        }
        Ok(config)
    }
    fn provider_environment(&self, config: &Value) -> Result<BTreeMap<String, String>> {
        let app = self.app()?;
        let mut env = app.config.environment();
        // LaunchContext carries a complete environment and adapters apply it
        // after their provider defaults. Preserve those defaults here before
        // workspace, per-session, daemon identity, and plugin overrides.
        env.extend(
            app.providers
                .entry(required(config, "provider")?)?
                .spec
                .env
                .clone(),
        );
        Ok(env)
    }
    async fn session_environment(
        &self,
        id: &str,
        config: &Value,
        workspace: Option<&Value>,
        reason: &str,
        purpose: &str,
        env: BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>> {
        let app = self.app()?;
        let request = json!({"agentId":id,"workspaceId":workspace,"provider":config["provider"],"cwd":config["cwd"],"reason":reason,"purpose":purpose,"env":env});
        let mut transformed = app.plugins.before("agent.session_open", request).await?;
        serde_json::from_value::<BTreeMap<String, String>>(transformed["env"].take())
            .context("Invalid plugin session environment")
    }
    async fn open_context(
        &self,
        id: &str,
        config: &Value,
        workspace: Option<&Value>,
        reason: &str,
        purpose: &str,
        env: BTreeMap<String, String>,
    ) -> Result<crate::providers::api::LaunchContext> {
        let env = self
            .session_environment(id, config, workspace, reason, purpose, env)
            .await?;
        let app = self.app()?;
        let mut context = app.mcp.launch_context(id, config, env).await?;
        context.env.remove(super::teams::PROJECT_CONTEXT);
        context.env.remove(super::profiles::PROFILE_CONTEXT);
        if app
            .providers
            .entry(required(config, "provider")?)?
            .spec
            .family
            == "omp"
            && let Some(workspace_id) = workspace.and_then(Value::as_str)
            && let Some(record) = app.projects.workspace(workspace_id).await?
            && let Some(project_id) = text(&record, "projectId")
        {
            context
                .env
                .insert(super::teams::PROJECT_CONTEXT.into(), project_id.into());
            super::profiles::bind(&mut context, project_id).await?;
        }
        Ok(context)
    }
    /// A provider history read beside (or without) the agent's own session. It
    /// holds no MCP grant: issuing one would revoke the live session's grant.
    pub(super) async fn history_context(
        &self,
        id: &str,
        config: &Value,
        workspace: Option<&Value>,
    ) -> Result<crate::providers::api::LaunchContext> {
        let app = self.app()?;
        let mut env = self.provider_environment(config)?;
        if let Some(workspace) = workspace.and_then(Value::as_str) {
            env.extend(app.projects.teardown_environment(workspace).await?);
        }
        env.insert("PSESS_AGENT_ID".into(), id.into());
        env.insert("PSESS_AGENT_CWD".into(), required(config, "cwd")?.into());
        let env = self
            .session_environment(id, config, workspace, "resume", "history", env)
            .await?;
        Ok(crate::providers::api::LaunchContext {
            agent_id: id.into(),
            home: app.home.clone(),
            executable: app.executable.clone(),
            env,
            mcp_servers: json!({}),
            tool_catalog: json!([]),
            tool_manifest: json!([]),
            tool_executor: None,
            cancel: app.cancel.child_token(),
        })
    }
    /// The stored launch configuration: provider handle metadata, then the
    /// record's config and last mode, then caller overrides.
    pub(super) fn stored_launch_config(
        record: &Value,
        handle: Option<&Value>,
        provider: &str,
        overrides: &Value,
    ) -> Value {
        let mut config = handle
            .and_then(|h| h.get("metadata"))
            .cloned()
            .unwrap_or(json!({}));
        object(&mut config).remove("ompDraft");
        merge(&mut config, &record["config"]);
        // A live cell may still carry the lastModeId it was loaded from.
        // Reload must use the effective mode, just like a cold resume.
        if let Some(mode) = text(record, "currentModeId").or_else(|| text(record, "lastModeId")) {
            config["modeId"] = json!(mode);
        }
        merge(&mut config, overrides);
        config["provider"] = json!(provider);
        if config.get("cwd").is_none() {
            config["cwd"] = record["cwd"].clone();
        }
        config
    }
    pub(super) async fn create_session(
        &self,
        mut config: Value,
        id: Option<String>,
        mut options: Value,
    ) -> Result<Value> {
        if self.closing.load(Ordering::Acquire) {
            bail!("Agent manager is shutting down");
        }
        let id = id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        uuid::Uuid::parse_str(&id).context("createAgent: agentId must be a UUID")?;
        let lane = self.lane(&id).await;
        let _lane = lane.lock().await;
        if self.upload_owner_exists(&id).await? {
            bail!("Agent '{id}' already exists");
        }
        let app = self.app()?;
        if config["internal"] != true {
            let mut request = json!({});
            request["config"] = config;
            if let Some(env) = options.get_mut("env") {
                request["env"] = env.take();
            }
            let mut transformed = app.plugins.before("agent.create", request).await?;
            config = transformed["config"].take();
            if let Some(env) = transformed.get_mut("env") {
                options["env"] = env.take();
            } else {
                object(&mut options).remove("env");
            }
        }
        // Keep an omitted OMP model distinct from an explicit choice. Only
        // the launch context knows the project defaults and worker role.
        let omp = app
            .providers
            .entry(required(&config, "provider")?)?
            .spec
            .family
            == "omp";
        let config = self.normalize_config(config, !omp).await?;
        let provider = required(&config, "provider")?;
        let factory = app.providers.get(provider)?;
        if !factory
            .is_available(json!({}), app.cancel.child_token())
            .await?
        {
            bail!("Provider '{provider}' is not available. Please ensure the CLI is installed.");
        }
        let timestamp = now();
        let mut snapshot = json!({"id":id,"provider":provider,"cwd":config["cwd"],"config":config,"createdAt":timestamp,"updatedAt":timestamp,"lastUserMessageAt":null,"title":options.get("initialTitle").or_else(||config.get("title")).cloned().unwrap_or(Value::Null),"labels":options.get("labels").cloned().unwrap_or(json!({})),"internal":config["internal"]==true,"persistence":null,"currentModeId":null,"requiresAttention":false,"attentionReason":null,"attentionTimestamp":null,"attention":{"requiresAttention":false},"archivedAt":null});
        for field in ["workspaceId", "owner"] {
            if let Some(value) = options.get(field) {
                snapshot[field] = value.clone();
            }
        }
        let (cell, receiver) = self.make_cell(&id, snapshot, true).await?;
        *cell.task.lock().await = Some(self.start_events(&id, &cell, receiver));
        let result = async {
            let mut env = self.provider_environment(&config)?;
            if let Some(workspace) = text(&options, "workspaceId") {
                env.extend(app.projects.teardown_environment(workspace).await?);
            }
            if let Some(overrides) = options.get("env").and_then(Value::as_object) {
                for (key, value) in overrides {
                    if let Some(value) = value.as_str() {
                        env.insert(key.clone(), value.to_owned());
                    }
                }
            }
            env.insert("PSESS_AGENT_ID".into(), id.clone());
            env.insert("PSESS_AGENT_CWD".into(), required(&config, "cwd")?.into());
            let context = self
                .open_context(
                    &id,
                    &config,
                    options.get("workspaceId"),
                    "create",
                    "interactive",
                    env,
                )
                .await?;
            let launch = self.launch_config(config)?;
            let session = factory
                .create_session(launch, context, options, cell.sink.clone())
                .await?;
            let snapshot = self
                .register_session(&id, &cell, session, None, false)
                .await?;
            if snapshot["internal"] != true {
                let _ = app
                    .plugins
                    .emit("agent.created", json!({"agent":hook_agent(&snapshot)}))
                    .await;
            }
            Ok(snapshot)
        }
        .await;
        if result.is_err() {
            self.discard_failed_registration(&id, &cell).await;
        }
        result
    }
    pub(super) async fn discard_failed_registration(&self, id: &str, cell: &Arc<AgentCell>) {
        let _mutation = cell.mutation.lock().await;
        {
            let mut data = cell.data.lock().await;
            data.owner_ended = true;
            cell.owner_ended.cancel();
        }
        cell.cancel.cancel();
        let session = cell.data.lock().await.session.take();
        if let Some(session) = session
            && let Err(error) = session.close().await
        {
            tracing::warn!(agent_id=id,%error,"Failed to close unregistered provider session");
        }
        self.agents.write().await.remove(id);
        if let Ok(app) = self.app() {
            app.mcp.revoke_agent(id).await;
        }
        if let Some(task) = cell.task.lock().await.take() {
            let _ = task.await;
        }
    }
    async fn register_session(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        session: Arc<dyn AgentSession>,
        persistence: Option<Value>,
        restoring: bool,
    ) -> Result<Value> {
        let _mutation = cell.mutation.lock().await;
        {
            cell.data.lock().await.session = Some(session.clone());
        }
        if self.closing.load(Ordering::Acquire) || cell.cancel.is_cancelled() {
            bail!("Agent manager is shutting down");
        }
        if restoring || persistence.is_none() {
            // Imports attach the journal before writing their initial rows.
            Self::attach_tool_journal(cell, session.as_ref()).await?;
        }
        self.drain_events(cell).await?;
        let capabilities = session.capabilities().clone();
        if capabilities["supportsMcpServers"] != true
            && cell.data.lock().await.snapshot["config"]["mcpServers"]
                .as_object()
                .is_some_and(|servers| !servers.is_empty())
        {
            bail!(
                "Provider '{}' does not support MCP servers",
                session.provider()
            );
        }
        let modes = session.available_modes().await.unwrap_or_default();
        let mode = session.current_mode().await.unwrap_or(None);
        let info = session.runtime_info().await.ok();
        let prime =
            !session.initial_timeline().is_empty() && !cell.data.lock().await.history_primed;
        if prime {
            self.hydrate_history(id, cell, false).await?;
        }
        let _commit = cell.commit.lock().await;
        let mut snapshot = {
            let data = cell.data.lock().await;
            if data.owner_ended {
                bail!("Agent provider session ended during registration");
            }
            data.snapshot.clone()
        };
        snapshot["capabilities"] = capabilities;
        snapshot["features"] = json!(session.features().as_ref());
        // The first inventory can arrive before the session is attached to the cell.
        let tasks = session.provider_tasks();
        if !tasks.is_empty() {
            snapshot["liveProviderTasks"] = Value::Array(tasks);
        }
        snapshot["availableModes"] = Value::Array(modes);
        snapshot["currentModeId"] = json!(mode);
        if let Some(mode) = mode {
            snapshot["config"]["modeId"] = json!(mode);
        }
        if let Some(info) = info {
            snapshot["runtimeInfo"] = info;
        }
        if let Some(handle) = session.describe_persistence().or(persistence) {
            if restoring
                && snapshot["_historyOnly"] != true
                && handle["metadata"]["ompDraft"] == true
            {
                clear_legacy_draft_failure(&mut snapshot);
            }
            snapshot["persistence"] = with_cwd(handle, &snapshot["cwd"]);
        }
        let permissions = session.pending_permissions();
        if !permissions.is_empty() {
            snapshot["pendingPermissions"] = Value::Array(permissions);
        }
        if snapshot["lifecycle"] == "initializing" {
            snapshot["lifecycle"] = json!("idle");
            snapshot["status"] = json!("idle");
        }
        // registerSession: restoring keeps the stored activity stamp so reopening a chat
        // does not rewrite the workspace's "last used" ordering.
        if !restoring {
            snapshot["updatedAt"] = json!(next_updated_at(&snapshot["updatedAt"]));
        }
        if !prime {
            for entry in session.initial_timeline() {
                for item in
                    notifications::project_agent_messages(entry.get("item").unwrap_or(entry))
                {
                    self.append_to_cell(id, cell, item, entry).await?;
                }
            }
        }
        if self.closing.load(Ordering::Acquire) || cell.cancel.is_cancelled() {
            bail!("Agent manager is shutting down");
        }
        self.persist_snapshot(&mut snapshot, !restoring).await?;
        {
            let mut data = cell.data.lock().await;
            cell.set_directory_permissions(&snapshot);
            data.ready = true;
            cell.activity.touch();
            data.snapshot = snapshot.clone();
        }
        self.publish_state(&snapshot);
        Ok(snapshot)
    }
    pub(super) async fn resume(
        &self,
        id: &str,
        overrides: Value,
        force_history: bool,
    ) -> Result<Value> {
        let lane = self.lane(id).await;
        let _lane = lane.lock().await;
        if let Ok(cell) = self.cell(id).await {
            let data = cell.data.lock().await;
            if data.serves_runtime()
                && !force_history
                && overrides.as_object().is_none_or(|o| o.is_empty())
            {
                return Ok(data.snapshot.clone());
            }
        }
        self.resume_unlocked(id, overrides, force_history, "resume")
            .await
    }
    pub(super) async fn reload(
        &self,
        id: &str,
        overrides: Value,
        force_history: bool,
    ) -> Result<Value> {
        let lane = self.lane(id).await;
        let _lane = lane.lock().await;
        self.resume_unlocked(id, overrides, force_history, "refresh")
            .await
    }
    async fn resume_unlocked(
        &self,
        id: &str,
        overrides: Value,
        force_history: bool,
        reason: &str,
    ) -> Result<Value> {
        if self.closing.load(Ordering::Acquire) {
            bail!("Agent manager is shutting down");
        }
        // Child reads in flight finish (and apply) before a parent session can
        // start publishing live child rows; new child reads wait for this.
        let _starting = self.child_read_gate(id).await.write_owned().await;
        let mut record = self
            .agent_snapshot(id)
            .await?
            .ok_or_else(|| anyhow!("Agent not found: {id}"))?;
        let stored_provider = text(&record, "provider").unwrap_or("").to_owned();
        if self.app()?.providers.spec(&stored_provider).is_none() {
            bail!("Agent {id} references unavailable provider '{stored_provider}'");
        }
        let existing = { self.agents.read().await.get(id).cloned() };
        if let Some(cell) = existing {
            self.close_cell(id, &cell).await?;
        }
        let handle = record.get("persistence").filter(|v| v.is_object()).cloned();
        if handle.is_none() {
            // agent-loading.ts: without a provider handle this starts the agent's first
            // session, so stored attention is not carried over.
            clear_attention(&mut record);
        }
        let provider = handle
            .as_ref()
            .and_then(|h| text(h, "provider"))
            .or_else(|| text(&record, "provider"))
            .ok_or_else(|| anyhow!("Agent has no provider"))?
            .to_owned();
        let config = Self::stored_launch_config(&record, handle.as_ref(), &provider, &overrides);
        let history = record.get("archivedAt").is_some_and(|v| !v.is_null());
        let config = self.normalize_config_for(config, true, history).await?;
        record["config"] = config.clone();
        record["cwd"] = config["cwd"].clone();
        record["_historyOnly"] = json!(history);
        let app = self.app()?;
        let factory = app.providers.get(&provider)?;
        if !factory
            .is_available(json!({}), app.cancel.child_token())
            .await?
        {
            bail!("Provider '{provider}' is not available. Please ensure the CLI is installed.");
        }
        let mut env = self.provider_environment(&config)?;
        if let Some(workspace) = text(&record, "workspaceId") {
            env.extend(app.projects.teardown_environment(workspace).await?);
        }
        env.insert("PSESS_AGENT_ID".into(), id.into());
        env.insert("PSESS_AGENT_CWD".into(), required(&config, "cwd")?.into());
        let workspace = record.get("workspaceId").cloned();
        let record_labels = record.get("labels").cloned().unwrap_or(json!({}));
        let record_owner = record
            .get("owner")
            .filter(|owner| !owner.is_null())
            .cloned();
        let config_internal = config["internal"] == true;
        let draft = !history
            && !config_internal
            && handle
                .as_ref()
                .is_some_and(|handle| unwritten_omp_candidate(&record, handle))
            && app.providers.entry(&provider)?.spec.family == "omp";
        let (cell, receiver) = self.make_cell(id, record, false).await?;
        *cell.task.lock().await = Some(self.start_events(id, &cell, receiver));
        let result = async {
            let context = self.open_context(
                id,
                &config,
                workspace.as_ref(),
                reason,
                if history { "history" } else { "interactive" },
                env,
            );
            let session = if let Some(handle) = handle.as_ref() {
                // The previous owner is closed and live events are staged. Read
                // the checkpoint alongside launch hooks, before provider startup.
                let checkpoint = cell.read_timeline(move |timeline| {
                    let mut options = resume_options(history, timeline)?;
                    if draft && timeline.next_seq() == 1 && timeline.native_revision().is_none() {
                        options["emptyOmpDraft"] = json!(true);
                    }
                    Ok(options)
                });
                let (options, context) = tokio::join!(checkpoint, context);
                let context = context?;
                let launch = self.launch_config(config)?;
                let mut options = options?;
                // Only a caller's explicit replacement may override OMP's saved-model
                // restore before RPC is ready. A stored setting or catalog default is not consent.
                if !history
                    && let Some(model) = text(&overrides, "model")
                        .map(str::trim)
                        .filter(|model| !model.is_empty() && *model != "default")
                    && app.providers.entry(&provider)?.spec.family == "omp"
                {
                    options["resumeModel"] = json!(model);
                }
                if force_history {
                    object(&mut options).remove("historyCheckpoint");
                }
                factory
                    .resume_session(handle.clone(), launch, context, options, cell.sink.clone())
                    .await?
            } else {
                let context = context.await?;
                let launch = self.launch_config(config)?;
                let mut options = json!({"labels":record_labels,"workspaceId":workspace});
                if let Some(owner) = &record_owner {
                    options["owner"] = owner.clone();
                }
                if config_internal {
                    options["persistSession"] = json!(false);
                }
                factory
                    .create_session(launch, context, options, cell.sink.clone())
                    .await?
            };
            let restoring = handle.is_some();
            self.register_session(id, &cell, session, handle, restoring)
                .await?;
            let needs_history = force_history || !cell.data.lock().await.history_primed;
            if needs_history {
                self.hydrate_history(id, &cell, force_history).await?;
            }
            Ok(cell.data.lock().await.snapshot.clone())
        }
        .await;
        match &result {
            Ok(_) => {
                // A live owner supersedes a recorded background failure.
                if self.preparations.clear_failure(id) {
                    self.publish_preparation(id).await;
                }
            }
            Err(_) => self.discard_failed_registration(id, &cell).await,
        }
        result
    }
    async fn attach_tool_journal(cell: &Arc<AgentCell>, session: &dyn AgentSession) -> Result<()> {
        let Some(journal) = session.tool_journal() else {
            return Ok(());
        };
        let timeline = cell.timeline.clone();
        tokio::task::spawn_blocking(move || {
            let mut timeline = timeline
                .lock()
                .map_err(|_| anyhow!("Timeline lock poisoned"))?;
            timeline.set_tool_journal(Some(journal));
            Ok(())
        })
        .await?
    }
    pub(super) async fn import_session(&self, input: Value) -> Result<Value> {
        let config = json!({"provider":input["provider"],"cwd":input["cwd"]});
        self.import_session_with_config(input, config).await
    }

    async fn import_session_with_config(&self, input: Value, config: Value) -> Result<Value> {
        let id = uuid::Uuid::new_v4().to_string();
        let app = self.app()?;
        let config = self.normalize_config(config, true).await?;
        let factory = app.providers.get(required(&config, "provider")?)?;
        let timestamp = now();
        let snapshot = json!({"id":id,"provider":config["provider"],"cwd":config["cwd"],"config":config,"createdAt":timestamp,"updatedAt":timestamp,"lastUserMessageAt":null,"workspaceId":input["workspaceId"],"labels":input.get("labels").cloned().unwrap_or(json!({})),"internal":false,"title":null,"archivedAt":null,"requiresAttention":false,"attentionReason":null,"attentionTimestamp":null});
        let (cell, receiver) = self.make_cell(&id, snapshot, true).await?;
        *cell.task.lock().await = Some(self.start_events(&id, &cell, receiver));
        let result = async {
            let mut env = self.provider_environment(&config)?;
            if let Some(workspace) = text(&input, "workspaceId") {
                env.extend(app.projects.teardown_environment(workspace).await?);
            }
            env.insert("PSESS_AGENT_ID".into(), id.clone());
            env.insert("PSESS_AGENT_CWD".into(), required(&config, "cwd")?.into());
            let context = self
                .open_context(
                    &id,
                    &config,
                    input.get("workspaceId"),
                    "import",
                    "interactive",
                    env,
                )
                .await?;
            let imported = factory
                .import_session(
                    input,
                    self.launch_config(config.clone())?,
                    config,
                    context,
                    cell.sink.clone(),
                )
                .await?;
            {
                let mut config = imported.config;
                strip_config_internal_servers(&mut config);
                object(&mut config).remove("daemonAppendSystemPrompt");
                let mut data = cell.data.lock().await;
                // resolveImportedAgentTitle: the first non-empty imported user message
                // titles the chat, preferring an explicit config title.
                let first_prompt = imported.timeline.iter().find_map(|entry| {
                    notifications::project_agent_messages(entry.get("item").unwrap_or(entry))
                        .into_iter()
                        .find_map(|item| {
                            (item["type"] == "user_message")
                                .then(|| item["text"].as_str().map(str::trim).map(str::to_owned))
                                .flatten()
                                .filter(|text| !text.is_empty())
                        })
                });
                data.snapshot["title"] = json!(first_prompt.and_then(|prompt| {
                    super::creation::title(text(&config, "title"), &prompt)
                }));
                data.snapshot["config"] = config;
            }
            Self::attach_tool_journal(&cell, imported.session.as_ref()).await?;
            for entry in imported.timeline {
                for item in
                    notifications::project_agent_messages(entry.get("item").unwrap_or(&entry))
                {
                    self.append_to_cell(&id, &cell, item, &entry).await?;
                }
            }
            let snapshot = self
                .register_session(
                    &id,
                    &cell,
                    imported.session,
                    Some(imported.persistence),
                    false,
                )
                .await?;
            for event in imported.provider_subagent_events {
                self.apply_event(&id, &cell, event, true).await?;
            }
            Ok(snapshot)
        }
        .await;
        if result.is_err() {
            self.discard_failed_registration(&id, &cell).await;
        }
        result
    }
    pub(super) async fn ensure_loaded(&self, id: &str) -> Result<Arc<AgentCell>> {
        let _resident = self.keep_runtime(id).await;
        Ok(self.load_for_control(id, None).await?.0)
    }

    /// The caller holds a runtime-use guard. A model change on a cold OMP session
    /// must reach the launch command, not an RPC that requires a running session.
    pub(super) async fn load_for_control(
        &self,
        id: &str,
        model: Option<&str>,
    ) -> Result<(Arc<AgentCell>, bool)> {
        if let Ok(cell) = self.cell(id).await
            && cell.data.lock().await.serves_runtime()
        {
            return Ok((cell, false));
        }
        let lane = self.lane(id).await;
        let _lane = lane.lock().await;
        if let Ok(cell) = self.cell(id).await
            && cell.data.lock().await.serves_runtime()
        {
            return Ok((cell, false));
        }
        let mut overrides = json!({});
        if let Some(model) = model
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "default")
            && let Some(record) = self.agent_snapshot(id).await?
            && record["archivedAt"].is_null()
            && record["persistence"].is_object()
            && self
                .app()?
                .providers
                .entry(required(&record, "provider")?)?
                .spec
                .family
                == "omp"
        {
            overrides["model"] = json!(model);
        }
        let applied = overrides.get("model").is_some();
        self.resume_unlocked(id, overrides, false, "resume").await?;
        Ok((self.cell(id).await?, applied))
    }
    pub(super) async fn hydrate_history(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        force: bool,
    ) -> Result<()> {
        self.hydrate_history_for(id, cell, force, None, false).await
    }
    pub(super) async fn hydrate_history_for(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        force: bool,
        initiating_source: Option<&str>,
        allow_removal: bool,
    ) -> Result<()> {
        let session = {
            let data = cell.data.lock().await;
            if data.history_primed && !force {
                return Ok(());
            }
            data.session
                .clone()
                .ok_or_else(|| anyhow!("Agent has no session"))?
        };
        let store = self.subagent_store.clone();
        let parent = id.to_owned();
        let internal = cell.data.lock().await.snapshot["internal"] == true;
        let root = (!internal)
            .then(|| self.app().map(|app| app.home.join("agent-subagents")))
            .transpose()?;
        let childless = tokio::task::spawn_blocking(move || {
            let Ok(mut store) = store.lock() else {
                return false;
            };
            if let Some(root) = root {
                store
                    .list_persisted(&root, &parent)
                    .is_ok_and(|(children, unreadable)| {
                        children.is_empty() && unreadable.is_empty()
                    })
            } else {
                store.list(&parent).is_empty()
            }
        })
        .await?;
        if !force && !allow_removal && childless {
            let revision = session.history_revision().await;
            let matches = cell
                .read_timeline(move |timeline| {
                    Ok(timeline.matches_native_revision(revision.as_ref()))
                })
                .await?;
            if matches {
                self.drain_events(cell).await?;
                self.release_event_stage(cell).await?;
                cell.data.lock().await.history_primed = true;
                return Ok(());
            }
        }
        {
            // A failed/partial replay must not leave an earlier certificate
            // eligible to bypass the next recovery attempt.
            let _commit = cell.commit.lock().await;
            Self::certify_history(cell, None).await?;
        }
        let (sink, mut receiver) = EventSink::channel(256, cell.cancel.child_token());
        let project = tokio::task::spawn_blocking(move || {
            use std::io::{BufWriter, Seek, Write};
            let mut replacement = Timeline::history_stage()?;
            let mut children = BufWriter::new(tempfile::tempfile()?);
            let mut has_children = false;
            let mut revision = None;
            while let Some(event) = receiver.blocking_recv() {
                if event["type"] == "timeline" {
                    for item in notifications::project_agent_messages(&event["item"]) {
                        replacement.append_history_item(item, &event)?;
                    }
                } else if event["type"] == "provider_subagent" {
                    serde_json::to_writer(&mut children, &event)?;
                    children.write_all(b"\n")?;
                    has_children = true;
                } else if event["type"] == "history_checkpoint" {
                    revision = event
                        .get("revision")
                        .filter(|value| value.is_object())
                        .cloned();
                }
            }
            children.flush()?;
            let mut children = children.into_inner().map_err(|error| error.into_error())?;
            children.rewind()?;
            Ok::<_, anyhow::Error>((replacement, children, has_children, revision))
        });
        let (result, staged) = tokio::join!(session.stream_history(sink), project);
        let coverage = result?;
        let (mut replacement, children, has_children, revision) = staged??;
        let journal = session.tool_journal();
        self.drain_events(cell).await?;
        let _commit = cell.commit.lock().await;
        let timeline = cell.timeline.clone();
        let path = self.timeline_path(id)?;
        let id_owned = id.to_owned();
        let store = self.subagent_store.clone();
        let snapshot = cell.data.lock().await.snapshot.clone();
        let root = (snapshot["internal"] != true)
            .then(|| self.app().map(|app| app.home.join("agent-subagents")))
            .transpose()?;
        let (epoch, subagent_outputs) = tokio::task::spawn_blocking(move || {
            let mut current = timeline
                .lock()
                .map_err(|_| anyhow!("Timeline lock poisoned"))?;
            // Projection and child envelopes were staged with bounded residency
            // while the provider streamed. Reconciliation still follows the
            // live-event drain and holds the same commit gate as publication.
            let epoch = if replacement.reconcile_history(&current, coverage, allow_removal)? {
                if coverage == crate::providers::api::HistoryCoverage::Complete && childless && !has_children {
                    replacement.set_replay_revision(revision);
                }
                if coverage == crate::providers::api::HistoryCoverage::Complete {
                    replacement.set_tool_journal(journal);
                }
                replacement.commit_history(&path, &id_owned)?;
                let epoch = replacement.epoch().to_owned();
                *current = replacement;
                Some(epoch)
            } else {
                current.certify_native_revision(None)?;
                tracing::warn!(agent_id=%id_owned, "Retaining canonical timeline: replay lacks complete identity coverage");
                None
            };
            drop(current);
            let outputs = if !has_children { Vec::new() } else {
                let events = serde_json::Deserializer::from_reader(std::io::BufReader::new(children))
                    .into_iter::<Value>().map(|event| event.map_err(anyhow::Error::from));
                store.lock().map_err(|_| anyhow!("Subagent lock poisoned"))?
                    .replay_history(root.as_deref(), &id_owned, events, timeline::SubagentReplay::Parent)?
            };
            Ok::<_, anyhow::Error>((epoch, outputs))
        })
        .await??;
        crate::allocator::release_unused();
        for output in subagent_outputs {
            self.publish_subagent_output(id, cell, &snapshot, output)
                .await?;
        }
        let mut snapshot = cell.data.lock().await.snapshot.clone();
        snapshot["historySync"] = json!({
            "status": if epoch.is_none() { "retained" }
                else if coverage == crate::providers::api::HistoryCoverage::Complete { "complete" } else { "partial" },
            "canonicalPreserved": epoch.is_none(),
        });
        self.commit_snapshot_locked(cell, snapshot, false).await?;
        drop(_commit);
        self.release_event_stage(cell).await?;
        cell.data.lock().await.history_primed = true;
        if let Some(epoch) = epoch {
            let mut event = json!({"type":"timeline_replacement","agentId":id,"epoch":epoch});
            if let Some(source) = initiating_source {
                event["initiatingSourceId"] = json!(source);
            }
            let _ = self.events.send(Arc::new(event));
        } else if allow_removal {
            bail!(
                "Provider rewind completed, but its history snapshot could not be safely reconciled; previous canonical history was preserved"
            );
        }
        Ok(())
    }
    pub(super) fn timeline_path(&self, id: &str) -> Result<PathBuf> {
        Ok(self
            .app()?
            .home
            .join("agent-timelines")
            .join(format!("{id}.sqlite3")))
    }
    /// Coalesced text/tool events share one durable projection transaction.
    pub(super) async fn apply_timeline_batch(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        mut events: Vec<Value>,
    ) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let _resident = cell.activity.gate.clone().read_owned().await;
        if cell.unloaded.load(Ordering::Acquire) {
            return Ok(());
        }
        cell.activity.touch();
        for event in &mut events {
            // This path deliberately excludes user echoes and notification
            // envelopes, which have additional per-event admission semantics.
            if event["type"] != "timeline"
                || !matches!(
                    text(&event["item"], "type"),
                    Some("assistant_message" | "reasoning" | "tool_call")
                )
            {
                bail!("Invalid coalesced timeline event");
            }
            event["item"] = timeline::limit_item_content(event["item"].take());
        }
        {
            let mut stage = cell.stage.lock().await;
            if let Some(stage) = stage.as_mut() {
                stage
                    .push(json!({"type":"__timeline_batch","events":events}))
                    .await?;
                return Ok(());
            }
        }
        let _commit = cell.commit.lock().await;
        let (mut snapshot, ready) = {
            let data = cell.data.lock().await;
            if !data.interrupted.is_empty() {
                events.retain(|event| {
                    !text(event, "turnId").is_some_and(|turn| data.interrupted.contains(turn))
                });
                if events.is_empty() {
                    return Ok(());
                }
            }
            (data.snapshot.clone(), data.ready)
        };
        for event in &mut events {
            // Out-of-band cards can span several foreground turns. Their
            // snapshots must keep one unscoped (turnId, callId) identity.
            if text(event, "turnId").is_none()
                && event["item"]["metadata"]["outOfBand"] != true
                && let Some(turn) = text(&snapshot, "activeTurnId")
            {
                event["turnId"] = json!(turn);
            }
            super::inspector::record(&mut snapshot, event);
        }
        let entries = events
            .iter_mut()
            .map(|event| (event["item"].take(), event.clone()))
            .collect();
        let timeline = cell.timeline.clone();
        let path = self.timeline_path(id)?;
        let owned_id = id.to_owned();
        let persistent = snapshot["internal"] != true;
        let rows = tokio::task::spawn_blocking(move || {
            let mut timeline = timeline
                .lock()
                .map_err(|_| anyhow!("Timeline lock poisoned"))?;
            if persistent {
                timeline.append_batch_persisted(&path, &owned_id, entries)
            } else {
                Ok(entries
                    .into_iter()
                    .map(|(item, options)| timeline.append(item, &options))
                    .collect())
            }
        })
        .await??;
        snapshot["updatedAt"] = json!(now());
        snapshot["status"] = snapshot["lifecycle"].clone();
        if ready {
            self.persist_snapshot(&mut snapshot, true).await?;
        }
        cell.replace_snapshot(&mut *cell.data.lock().await, &snapshot);
        if ready {
            self.publish_state(&snapshot);
            for (mut event, mut row) in events.into_iter().zip(rows) {
                // Append returns the original source row, not the merged projection.
                event["item"] = row["item"].take();
                self.publish_stream(id, cell, event, Some(row)).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn append_to_cell(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        item: Value,
        options: &Value,
    ) -> Result<Value> {
        let persistent = cell.data.lock().await.snapshot["internal"] != true;
        let timeline = cell.timeline.clone();
        let path = self.timeline_path(id)?;
        let id = id.to_owned();
        let options = options.clone();
        tokio::task::spawn_blocking(move || {
            let mut timeline = timeline
                .lock()
                .map_err(|_| anyhow!("Timeline lock poisoned"))?;
            if persistent {
                timeline.append_persisted(&path, &id, item, &options)
            } else {
                Ok(timeline.append(item, &options))
            }
        })
        .await?
    }
    async fn reconcile_timeline_message(&self, id: &str, cell: &Arc<AgentCell>, event: Value) {
        let codex_moderation = event["reason"] == "codex_moderation";
        let snapshot = cell.data.lock().await.snapshot.clone();
        let timeline = cell.timeline.clone();
        let events = self.events.clone();
        let agent_id = id.to_owned();
        let destination = if snapshot["internal"] == true {
            Ok(None)
        } else {
            self.timeline_path(id).map(Some)
        };
        let provider = snapshot["provider"].clone();
        let expected_provider = provider.clone();
        let result = tokio::task::spawn_blocking(move || -> Result<()> {
            if !expected_provider.is_string() || event["provider"] != expected_provider {
                bail!("Reconciliation provider does not match the current agent");
            }
            let destination = destination?;
            let mut timeline = timeline
                .lock()
                .map_err(|_| anyhow!("Timeline lock poisoned"))?;
            if let Some(epoch) = timeline.reconcile_message(
                &event,
                destination.as_deref().map(|path| (path, agent_id.as_str())),
            )? {
                // Keep publication with the admitted synchronous commit. Dropping
                // its async waiter must not leave observers on the obsolete epoch.
                let _ = events.send(Arc::new(json!({
                    "type":"timeline_replacement","agentId":agent_id,"epoch":epoch
                })));
            }
            Ok(())
        })
        .await;
        let failure = match result {
            Ok(Ok(())) => return,
            Ok(Err(error)) => error,
            Err(error) => anyhow!(error),
        };
        tracing::warn!(agent_id=id, error=%failure, "Retaining canonical timeline after rejected message correction");
        // A failed checkpoint cannot persist an error row either. Send the ordinary
        // timeline error without changing canonical history or failing its owner.
        let error = json!({
            "type":"timeline","provider":provider,
            "item":{
                "type":"error",
                "message":if codex_moderation {
                    "Codex withheld a response, but its earlier text could not be removed from the saved timeline."
                } else {
                    "The final OMP message could not be safely applied. Previous history was retained. Retry loading native history to recover the final content."
                },
                "metadata":{
                    "code":if codex_moderation {"codex_moderation_redaction_failed"} else {"omp_timeline_reconcile_retained"},
                    "recovery":{"action":"reload_native_history","canonicalPreserved":true}
                }
            }
        });
        if let Err(error) = self.publish_stream(id, cell, error, None).await {
            tracing::warn!(agent_id=id, error=%error, "Unable to publish message correction recovery notice");
        }
    }
    async fn apply_catalog_change(&self, id: &str, cell: &Arc<AgentCell>, event: &Value) {
        let snapshot = cell.data.lock().await.snapshot.clone();
        let (Some(provider), Some(cwd), Some(models), true) = (
            snapshot["provider"].as_str(),
            snapshot["cwd"].as_str(),
            event["models"].as_array(),
            event["provider"] == snapshot["provider"],
        ) else {
            tracing::warn!(agent_id = id, "Ignoring an invalid catalog change event");
            return;
        };
        let Ok(app) = self.app() else {
            return;
        };
        if let Err(error) = app
            .providers
            .omp_catalog_changed(provider, std::path::Path::new(cwd), models.clone())
            .await
        {
            tracing::warn!(agent_id = id, error = %error, "Unable to refresh the provider catalog");
        }
    }
    /// Type-erased import. Importing applies the new agent's events, a path that can
    /// reach `import_native_fork` again, so the future cannot be a nested opaque type.
    fn detached_import(
        manager: Arc<AgentManager>,
        input: Value,
        config: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send>> {
        Box::pin(async move { manager.import_session_with_config(input, config).await })
    }
    /// Opens a provider's native fork file as a new agent. The import starts
    /// another provider runtime, so it runs in the background instead of holding
    /// this agent's event order; its outcome is reported in this agent's timeline.
    async fn import_native_fork(&self, id: &str, cell: &Arc<AgentCell>, event: &Value) {
        let snapshot = cell.data.lock().await.snapshot.clone();
        let file = event["sessionFile"]
            .as_str()
            .filter(|file| std::path::Path::new(file).is_absolute());
        // Only the agent's own provider may announce a fork of its session.
        let (Some(file), true) = (file, event["provider"] == snapshot["provider"]) else {
            tracing::warn!(agent_id = id, "Ignoring an invalid native fork event");
            return;
        };
        let Ok(app) = self.app() else {
            return;
        };
        let sink = cell.sink.clone();
        let source = id.to_owned();
        let mut labels = snapshot["labels"].as_object().cloned().unwrap_or_default();
        labels.insert("passession.fork-of".into(), json!(id));
        labels.remove("passession.handoff-from");
        let input = json!({
            "provider": snapshot["provider"],
            "cwd": snapshot["cwd"],
            "workspaceId": snapshot["workspaceId"],
            "labels": labels,
            "providerHandleId": file,
        });
        let manager = app.agents.clone();
        tokio::spawn(async move {
            let import = async {
                let config = native_fork_config(&snapshot)?;
                Self::detached_import(manager, input, config).await
            };
            let (level, message) = match import.await {
                Ok(created) => (
                    "info",
                    format!(
                        "Forked this conversation into a new agent ({}).",
                        created["title"]
                            .as_str()
                            .or(created["id"].as_str())
                            .unwrap_or("untitled")
                    ),
                ),
                Err(error) => (
                    "error",
                    format!("Could not open the fork as a new agent: {error}"),
                ),
            };
            let notice = json!({"type":"timeline","provider":snapshot["provider"],
                "item":{"type":"notification","level":level,"message":message}});
            if let Err(error) = sink.emit(notice).await {
                tracing::warn!(agent_id = source, error = %error, "Unable to report a native fork");
            }
        });
    }
    pub(super) async fn apply_event(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        mut event: Value,
        from_history: bool,
    ) -> Result<()> {
        if event["type"] == "__timeline_batch" {
            let Value::Array(events) = event["events"].take() else {
                bail!("Invalid staged timeline batch");
            };
            return self.apply_timeline_batch(id, cell, events).await;
        }
        let _resident = cell.activity.gate.clone().read_owned().await;
        if cell.unloaded.load(Ordering::Acquire) {
            return Ok(());
        }
        let chrome = event["type"] == extension_ui::EVENT;
        if !chrome {
            cell.activity.touch();
        }
        if event["type"] == "omp_catalog_changed" {
            // A live runtime registered or removed model providers (login, logout,
            // omp-kiro accounts); the shared catalog follows without a restart.
            if !from_history {
                self.apply_catalog_change(id, cell, &event).await;
            }
            return Ok(());
        }
        if event["type"] == "omp_fork_ready" {
            // A provider-native fork becomes a new agent; it is never part of this
            // agent's history or wire stream.
            if !from_history {
                self.import_native_fork(id, cell, &event).await;
            }
            return Ok(());
        }
        if event["type"] == "timeline" {
            event["item"] = timeline::limit_item_content(event["item"].take());
        }
        if !from_history {
            let mut stage = cell.stage.lock().await;
            if let Some(stage) = stage.as_mut() {
                stage.push(event).await?;
                return Ok(());
            }
        }
        let _commit = cell.commit.lock().await;
        if chrome {
            if !from_history {
                let mut data = cell.data.lock().await;
                if !data.owner_ended && data.snapshot["_historyOnly"] != true {
                    let changed =
                        extension_ui::apply(&mut data.snapshot[extension_ui::SNAPSHOT_KEY], event);
                    if data.snapshot[extension_ui::SNAPSHOT_KEY].is_null() {
                        object(&mut data.snapshot).remove(extension_ui::SNAPSHOT_KEY);
                    }
                    // Neither status traffic nor widget traffic earns a timeline
                    // sequence, an activity stamp, or a storage write.
                    if changed && data.ready {
                        self.publish_state(&data.snapshot);
                    }
                }
            }
            return Ok(());
        }
        // An interrupted owner can still have buffered output on its reader.
        // Do not apply it to a replacement. Ordinary completions may still
        // publish native identities, and replay is independent of live turns.
        if !from_history
            && matches!(
                text(&event, "type"),
                Some(
                    "timeline"
                        | "timeline_reconcile"
                        | "permission_requested"
                        | "permission_resolved"
                        | "usage_updated"
                        | "provider_queue_changed"
                )
            )
            && let Some(turn) = text(&event, "turnId")
            && cell.data.lock().await.interrupted.contains(turn)
        {
            return Ok(());
        }
        if event["type"] == "timeline_reconcile" {
            self.reconcile_timeline_message(id, cell, event).await;
            return Ok(());
        }
        if event["type"] == "provider_subagent" && event["event"]["type"] == "replay" {
            // Applied in the parent's event order; the outcome goes to the
            // provider and the reader. A failed replay never ends the parent's owner.
            self.apply_published_replay(id, &event).await;
            return Ok(());
        }
        if event["type"] == "provider_subagent" {
            Self::certify_history(cell, None).await?;
            self.apply_subagent_event(id, cell, &event, !from_history)
                .await?;
            return Ok(());
        }
        if event["type"] == "provider_job_history" {
            if !from_history && let Value::Array(rows) = event["rows"].take() {
                let mut snapshot = {
                    let data = cell.data.lock().await;
                    if data.owner_ended || event["provider"] != data.snapshot["provider"] {
                        return Ok(());
                    }
                    data.snapshot.clone()
                };
                if super::job_history::merge(&mut snapshot, rows) {
                    self.commit_snapshot_locked(cell, snapshot, false).await?;
                }
            }
            return Ok(());
        }
        if event["type"] == "provider_tasks_changed" {
            // Read the current runtime at publication time, not a queued copy
            // that may already have been superseded by a terminal frame.
            if !from_history {
                let mut data = cell.data.lock().await;
                let tasks = data
                    .session
                    .as_ref()
                    .filter(|_| !data.owner_ended && data.snapshot["archivedAt"].is_null())
                    .map(|session| session.provider_tasks())
                    .unwrap_or_default();
                if tasks.is_empty() {
                    object(&mut data.snapshot).remove("liveProviderTasks");
                } else {
                    data.snapshot["liveProviderTasks"] = Value::Array(tasks);
                }
                if data.ready {
                    self.publish_state(&data.snapshot);
                }
            }
            return Ok(());
        }
        if event["type"] == "provider_queue_changed" {
            // The provider's own list of user messages it accepted but has not read yet.
            if !from_history {
                let mut data = cell.data.lock().await;
                let previous = data.snapshot.get("queuedMessages").cloned();
                match event["messages"].as_array() {
                    Some(messages) if !messages.is_empty() && !data.owner_ended => {
                        let mut queued = messages.clone();
                        for message in &mut queued {
                            if let Some((_, prompt)) = message["text"]
                                .as_str()
                                .and_then(crate::activity::fork::history_parts)
                            {
                                message["text"] = Value::String(prompt.to_owned());
                            }
                        }
                        data.snapshot["queuedMessages"] = Value::Array(queued);
                    }
                    _ => {
                        object(&mut data.snapshot).remove("queuedMessages");
                    }
                }
                if data.ready && data.snapshot.get("queuedMessages") != previous.as_ref() {
                    self.publish_state(&data.snapshot);
                }
            }
            return Ok(());
        }
        if event["type"] == "turn_waiting" {
            // The provider's open run paused until outside work (a background job, child
            // agent or peer message) resumes it; the turn stays open meanwhile.
            if !from_history {
                let mut data = cell.data.lock().await;
                let turn = text(&event, "turnId");
                if let Some(active) = data
                    .snapshot
                    .get_mut("activeTurn")
                    .filter(|active| active.is_object())
                    .filter(|active| turn.is_none_or(|turn| active["turnId"] == turn))
                {
                    let previous = active.get("waitingFor").cloned();
                    match event["waitingFor"].as_str() {
                        Some(reason) => active["waitingFor"] = json!(reason),
                        None => {
                            object(active).remove("waitingFor");
                        }
                    }
                    if data.ready
                        && data.snapshot["activeTurn"].get("waitingFor") != previous.as_ref()
                    {
                        self.publish_state(&data.snapshot);
                    }
                }
            }
            return Ok(());
        }
        let (mut snapshot, ready, owner_ended) = {
            let data = cell.data.lock().await;
            (data.snapshot.clone(), data.ready, data.owner_ended)
        };
        let previous_lifecycle = snapshot["lifecycle"].as_str().map(str::to_owned);
        let kind = required(&event, "type")?.to_owned();
        let session_ended = !from_history && kind == "turn_failed" && event["sessionEnded"] == true;
        let stopped = session_ended
            && (cell.cancel.is_cancelled()
                || self.app().is_ok_and(|app| app.cancel.is_cancelled()));
        if owner_ended
            && (matches!(
                kind.as_str(),
                "turn_started" | "turn_completed" | "turn_canceled"
            ) || (kind == "turn_failed" && snapshot["lifecycle"] == "closed"))
        {
            return Ok(());
        }
        if session_ended {
            // Process exit terminates the session, not just the provider turn that
            // happened to be current when the process watcher observed it.
            event["turnId"] = snapshot["activeTurnId"].clone();
        }
        let mut turn = text(&event, "turnId").map(str::to_owned);
        if turn.is_none()
            && !from_history
            && (kind != "timeline" || event["item"]["metadata"]["outOfBand"] != true)
            && matches!(
                kind.as_str(),
                "turn_started"
                    | "turn_completed"
                    | "turn_failed"
                    | "turn_canceled"
                    | "timeline"
                    | "permission_requested"
                    | "permission_resolved"
            )
        {
            turn = text(&snapshot, "activeTurnId")
                .map(str::to_owned)
                .or_else(|| {
                    (kind == "turn_started").then(|| format!("autonomous-{}", uuid::Uuid::new_v4()))
                });
            if let Some(turn) = &turn {
                event["turnId"] = json!(turn);
            }
        }
        let stale = turn.as_ref().is_some_and(|turn| {
            text(&snapshot, "activeTurnId").is_some_and(|active| active != turn)
        }) || if let Some(turn) = &turn {
            cell.data.lock().await.finalized.contains(turn)
        } else {
            false
        };
        if stale
            && !session_ended
            && matches!(
                kind.as_str(),
                "turn_started" | "turn_completed" | "turn_failed" | "turn_canceled"
            )
        {
            return Ok(());
        }
        let mut streams = Vec::new();
        let mut resolutions = Vec::new();
        let mut dispatch = true;
        let mut attention = None;
        match kind.as_str() {
            "thread_started" => {
                let session = cell.data.lock().await.session.clone();
                if let Some(handle) = session.and_then(|session| session.describe_persistence()) {
                    snapshot["persistence"] = with_cwd(handle, &snapshot["cwd"]);
                } else if snapshot["persistence"].is_null() {
                    snapshot["persistence"] = with_cwd(
                        json!({"provider":snapshot["provider"],"sessionId":event["sessionId"]}),
                        &snapshot["cwd"],
                    );
                }
            }
            "turn_started" => {
                // agent-manager.ts onStreamTurnStarted: the manager already published the
                // accepted foreground start, so the provider's duplicate is suppressed.
                let foreground =
                    turn.is_some() && text(&snapshot, "activeForegroundTurnId") == turn.as_deref();
                if !from_history && !stale && !foreground {
                    snapshot["lifecycle"] = json!("running");
                    snapshot["activeTurnId"] = json!(turn);
                    snapshot["activeTurn"] = json!({"turnId":turn,"startedAt":now()});
                    snapshot["lastError"] = Value::Null;
                } else {
                    dispatch = false;
                }
            }
            "turn_completed" | "turn_canceled" | "turn_failed" => {
                if stale && !session_ended {
                    dispatch = false;
                } else if !from_history {
                    let replacing = {
                        let mut data = cell.data.lock().await;
                        if session_ended {
                            data.owner_ended = true;
                            data.session = None;
                            data.pending_replacement = false;
                            snapshot["_live"] = json!(false);
                            clear_runtime_controls(&mut snapshot);
                            cell.owner_ended.cancel();
                            // Provider shutdown can precede close_cell. An idle exit
                            // owns no turn and cannot overwrite the last real outcome.
                            if stopped && turn.is_none() {
                                cell.replace_snapshot(&mut data, &snapshot);
                                return Ok(());
                            }
                        }
                        if let Some(turn) = &turn
                            && !data.finalized.contains(turn)
                        {
                            if kind == "turn_canceled" {
                                data.interrupted.insert(turn.clone());
                            }
                            data.finalized.push_back(turn.clone());
                            if data.finalized.len() > 4096
                                && let Some(expired) = data.finalized.pop_front()
                            {
                                data.interrupted.remove(&expired);
                            }
                        }
                        data.pending_replacement
                    };
                    // finalizeForegroundTurn: a replacing prompt holds the agent busy unless the
                    // settled turn failed.
                    snapshot["lifecycle"] = json!(if kind == "turn_failed" {
                        "error"
                    } else if replacing {
                        "running"
                    } else {
                        "idle"
                    });
                    snapshot["activeTurnId"] = Value::Null;
                    snapshot["activeForegroundTurnId"] = Value::Null;
                    snapshot["activeTurn"] = Value::Null;
                    // The provider reads queued messages within the run, or carries them into
                    // the run it starts next, which records them; none stays queued here.
                    object(&mut snapshot).remove("queuedMessages");
                    if kind != "turn_completed"
                        && let Some(pending) = snapshot["pendingPermissions"].as_array_mut()
                        && !pending.is_empty()
                    {
                        let mut data = cell.data.lock().await;
                        let independent = data
                            .session
                            .as_ref()
                            .map(|session| session.independent_permission_ids())
                            .unwrap_or_default();
                        for request in pending.iter() {
                            let request_id = required(request, "id")?;
                            if independent.iter().any(|id| id == request_id) {
                                continue;
                            }
                            let resolution = json!({"type":"permission_resolved","provider":event["provider"],"requestId":request_id,"resolution":{"behavior":"deny","message":if kind=="turn_failed"{"Turn failed"}else{"Interrupted"}}});
                            data.resolutions
                                .insert(request_id.into(), resolution.clone());
                            resolutions.push(resolution);
                        }
                        pending.retain(|request| independent.iter().any(|id| request["id"] == *id));
                    }
                    snapshot["lastTurnOutcome"] = json!(kind);
                    if let Some(turn) = &turn {
                        snapshot["lastTurnId"] = json!(turn);
                    }
                    if let Some(usage) = event.get("usage") {
                        merge(&mut snapshot["lastUsage"], usage);
                    }
                    if kind == "turn_failed" && !stopped {
                        snapshot["lastError"] = event["error"].clone();
                        // appendSystemErrorTimelineMessage: the failure is an assistant row,
                        // skipped when it repeats the latest item.
                        let item = json!({"type":"assistant_message","daemonOwned":true,
                            "text":format!("{SYSTEM_ERROR_PREFIX} {}", turn_failed_message(&event))});
                        let repeated = cell
                            .read_timeline(|timeline| timeline.last_item())
                            .await?
                            .is_some_and(|last| {
                                last["type"] == "assistant_message" && last["text"] == item["text"]
                            });
                        if !repeated {
                            let row = self
                                .append_to_cell(id, cell, item.clone(), &json!({}))
                                .await?;
                            streams.push((
                                json!({"type":"timeline","provider":event["provider"],"item":item}),
                                row,
                            ));
                        }
                    } else if kind != "turn_failed" {
                        object(&mut snapshot).remove("lastError");
                    }
                }
            }
            "usage_updated" => snapshot["lastUsage"] = event["usage"].clone(),
            "mode_changed" => {
                snapshot["currentModeId"] = event["currentModeId"].clone();
                snapshot["availableModes"] = event["availableModes"].clone();
                if !event["currentModeId"].is_null() {
                    snapshot["config"]["modeId"] = event["currentModeId"].clone();
                }
                if snapshot["runtimeInfo"].is_object() {
                    snapshot["runtimeInfo"]["modeId"] = event["currentModeId"].clone();
                }
                dispatch = false;
            }
            "model_changed" => {
                snapshot["runtimeInfo"] = event["runtimeInfo"].clone();
                // Top-level `model` and `thinkingOptionId` report that the configured
                // values changed (cycled or not restorable), not just runtime details.
                if event["model"].is_string() {
                    snapshot["config"]["model"] = event["model"].clone();
                }
                match event.get("thinkingOptionId") {
                    Some(Value::Null) => {
                        object(&mut snapshot["config"]).remove("thinkingOptionId");
                    }
                    Some(level) => snapshot["config"]["thinkingOptionId"] = level.clone(),
                    None => {}
                }
                // A model change can change which feature pickers apply (e.g. accounts).
                if event["runtimeInfo"]["features"].is_array() {
                    snapshot["features"] = event["runtimeInfo"]["features"].clone();
                }
                if let Some(mode) = event["runtimeInfo"].get("modeId") {
                    snapshot["currentModeId"] = mode.clone();
                    if !mode.is_null() {
                        snapshot["config"]["modeId"] = mode.clone();
                    }
                }
                dispatch = false;
            }
            "thinking_option_changed" => {
                if event["thinkingOptionId"].is_null() {
                    object(&mut snapshot["config"]).remove("thinkingOptionId");
                } else {
                    snapshot["config"]["thinkingOptionId"] = event["thinkingOptionId"].clone();
                }
                if snapshot["runtimeInfo"].is_object() {
                    snapshot["runtimeInfo"]["thinkingOptionId"] = event["thinkingOptionId"].clone();
                }
                dispatch = false;
            }
            "permission_requested" => {
                let request = &event["request"];
                let request_id = required(request, "id")?;
                let mut data = cell.data.lock().await;
                if data.resolutions.remove(request_id).is_none() {
                    let permissions = snapshot["pendingPermissions"]
                        .as_array_mut()
                        .ok_or_else(|| anyhow!("Invalid permissions state"))?;
                    // onStreamPermissionRequested: only the first outstanding request raises
                    // attention, and it is a broadcast, not the agent's unread state.
                    if permissions.is_empty() {
                        attention = Some("permission");
                    }
                    if let Some(previous) = permissions
                        .iter_mut()
                        .find(|value| text(value, "id") == Some(request_id))
                    {
                        *previous = request.clone();
                    } else {
                        permissions.push(request.clone());
                    }
                } else {
                    dispatch = false;
                }
            }
            "permission_resolved" => {
                let request_id = required(&event, "requestId")?;
                if let Some(permissions) = snapshot["pendingPermissions"].as_array_mut() {
                    let before = permissions.len();
                    permissions.retain(|value| text(value, "id") != Some(request_id));
                    if before == permissions.len() {
                        cell.data
                            .lock()
                            .await
                            .resolutions
                            .insert(request_id.into(), event.clone());
                        dispatch = false;
                    }
                }
                if snapshot["pendingPermissions"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
                    && snapshot["attentionReason"] == "permission"
                {
                    clear_attention(&mut snapshot);
                }
            }
            "attention_required" => {
                if event
                    .get("timestamp")
                    .is_none_or(|value| !value.is_string())
                {
                    event["timestamp"] = json!(now());
                }
            }
            "timeline" => {
                dispatch = false;
                for mut item in notifications::project_agent_messages(&event["item"]) {
                    let mut options = event.clone();
                    if item["type"] == "user_message"
                        && let Some(message_id) = text(&item, "clientMessageId").map(str::to_owned)
                    {
                        // Read by the agent: the message is in the timeline, no longer queued.
                        unqueue(&mut snapshot, &message_id);
                        // A provider echo of a recorded submission only adds its native identity.
                        let timeline = cell.timeline.clone();
                        let path = self.timeline_path(id);
                        let agent_id = id.to_owned();
                        let internal = snapshot["internal"] == true;
                        let submitted = message_id.clone();
                        let provider_id = text(&item, "messageId").map(str::to_owned);
                        let exists = tokio::task::spawn_blocking(move || {
                            let mut timeline = timeline
                                .lock()
                                .map_err(|_| anyhow!("Timeline lock poisoned"))?;
                            if timeline.submitted_user_message(&submitted)?.is_none() {
                                return Ok::<_, anyhow::Error>(false);
                            }
                            if let Some(provider_id) = provider_id {
                                if internal {
                                    timeline
                                        .enrich_submitted_user_message(&submitted, &provider_id);
                                } else {
                                    timeline.enrich_submitted_persisted(
                                        &path?,
                                        &agent_id,
                                        &submitted,
                                        &provider_id,
                                    )?;
                                }
                            }
                            Ok(true)
                        })
                        .await??;
                        if exists {
                            continue;
                        }
                        if let Some(provider_id) = item.get("messageId") {
                            options["providerMessageId"] = provider_id.clone();
                        }
                        item["messageId"] = json!(message_id);
                    }
                    let row = self
                        .append_to_cell(id, cell, item.clone(), &options)
                        .await?;
                    if item["type"] == "user_message" && !from_history {
                        snapshot["lastUserMessageAt"] = json!(now());
                    }
                    let mut stream = event.clone();
                    stream["item"] = item;
                    streams.push((stream, row));
                }
            }
            _ => {}
        }
        if attention.is_none() && !from_history {
            attention = transition_attention(previous_lifecycle.as_deref(), &mut snapshot);
        }
        let attention_timestamp = if attention == Some("permission") {
            now()
        } else {
            text(&snapshot, "attentionTimestamp")
                .map(str::to_owned)
                .unwrap_or_else(now)
        };
        if !from_history {
            snapshot["updatedAt"] = json!(now());
            super::inspector::record(&mut snapshot, &event);
        }
        snapshot["status"] = snapshot["lifecycle"].clone();
        if ready {
            self.persist_snapshot(&mut snapshot, !from_history).await?;
        }
        cell.replace_snapshot(&mut *cell.data.lock().await, &snapshot);
        if ready && from_history {
            self.publications.note_snapshot(&snapshot);
        }
        if ready && !from_history {
            self.publish_state(&snapshot);
            for (stream, row) in streams {
                self.publish_stream(id, cell, stream, Some(row)).await?;
            }
            for resolution in resolutions {
                self.publish_stream(id, cell, resolution, None).await?;
            }
            if let Some(reason) = attention.filter(|_| snapshot["internal"] != true) {
                self.publish_stream(id,cell,json!({"type":"attention_required","provider":snapshot["provider"],"reason":reason,"timestamp":attention_timestamp}),None).await?;
            }
            if dispatch {
                self.publish_stream(id, cell, event, None).await?;
            }
        }
        Ok(())
    }
    /// `live`: reported by the running provider now, not imported history;
    /// only a live `running` upsert may bring a deleted child back.
    async fn apply_subagent_event(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        event: &Value,
        live: bool,
    ) -> Result<()> {
        let snapshot = cell.data.lock().await.snapshot.clone();
        if event["event"]["type"] == "codex_moderation"
            && (!live || event["provider"] != snapshot["provider"])
        {
            bail!("Codex moderation does not match the active subagent owner");
        }
        let store = self.subagent_store.clone();
        let root = (snapshot["internal"] != true)
            .then(|| self.app().map(|app| app.home.join("agent-subagents")))
            .transpose()?;
        let parent = id.to_owned();
        let event = event.clone();
        let output = tokio::task::spawn_blocking(move || {
            let mut store = store
                .lock()
                .map_err(|_| anyhow!("Subagent lock poisoned"))?;
            let provider = required(&event, "provider")?;
            if live && event["event"]["type"] == "reconcile" {
                return match store.reconcile_roster(
                    root.as_deref(), &parent, provider, &event["event"]["activeIds"],
                ) {
                    Ok(outputs) => Ok(Value::Array(outputs)),
                    Err(error) if error.downcast_ref::<timeline::SubagentStorageUnavailable>().is_some() => {
                        tracing::warn!(agent_id = parent, %error, "Could not reconcile the provider subagent roster");
                        Ok(Value::Null)
                    }
                    Err(error) => Err(error),
                };
            }
            match root {
                Some(root) => {
                    store.apply_persisted_event(&root, &parent, provider, &event["event"], live)
                }
                None => store.apply(&parent, provider, &event["event"]),
            }
        })
        .await??;
        if let Value::Array(outputs) = output {
            for output in outputs {
                self.publish_subagent_output(id, cell, &snapshot, output)
                    .await?;
            }
            Ok(())
        } else {
            self.publish_subagent_output(id, cell, &snapshot, output)
                .await
        }
    }
    async fn publish_subagent_output(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        snapshot: &Value,
        output: Value,
    ) -> Result<()> {
        if cell.data.lock().await.ready {
            self.emit_subagent_output(id, snapshot["internal"] == true, output)
                .await?;
        }
        Ok(())
    }
    /// Publishes one stored child change. Lazy child-body reads use this
    /// without a parent runtime; descriptors leave without their `source` and
    /// with the child's current native-refresh state.
    pub(super) async fn emit_subagent_output(
        &self,
        id: &str,
        internal: bool,
        mut output: Value,
    ) -> Result<()> {
        // A dropped event (deleted child or no descriptor change) publishes nothing.
        if output.is_null() {
            return Ok(());
        }
        if let Some(descriptor) = output.get_mut("subagent") {
            *descriptor = timeline::public_subagent(descriptor.take());
            self.overlay_subagent_refresh(descriptor);
        }
        let _ = self
            .events
            .send(Arc::new(json!({"type":"provider_subagent","event":output})));
        if !internal {
            let payload = match text(&output, "type") {
                Some("upsert") => json!({"kind":"upsert","subagent":output["subagent"]}),
                Some("timeline") => {
                    json!({"kind":"timeline","parentAgentId":id,"subagentId":output["subagentId"],"provider":output["provider"],"item":output["row"]["item"],"timestamp":output["row"]["timestamp"],"seq":output["row"]["seq"],"epoch":output["epoch"]})
                }
                _ => {
                    json!({"kind":"remove","parentAgentId":id,"subagentId":output["subagentId"]})
                }
            };
            self.app()?
                .transport
                .publish_event(json!({"type":"agent.provider_subagents.update","payload":payload}))
                .await?;
        }
        Ok(())
    }
    pub(super) async fn publish_stream(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        mut event: Value,
        row: Option<Value>,
    ) -> Result<()> {
        if event["type"] == "timeline" {
            event["item"] = timeline::limit_item_content(event["item"].take());
        }
        let mut output = json!({"type":"agent_stream","agentId":id});
        output["event"] = event;
        if let Some(row) = row {
            output["seq"] = row["seq"].clone();
            output["timestamp"] = row["timestamp"].clone();
            output["epoch"] = json!(
                cell.timeline
                    .lock()
                    .map_err(|_| anyhow!("Timeline lock poisoned"))?
                    .epoch()
            );
        }
        let output = Arc::new(output);
        let _ = self.events.send(output.clone());
        let event = &output["event"];
        let (hook, attention_snapshot) = {
            let data = cell.data.lock().await;
            if data.snapshot["internal"] == true {
                return Ok(());
            }
            (
                hook_stream(&data.snapshot, event),
                (event["type"] == "attention_required").then(|| data.snapshot.clone()),
            )
        };
        let app = self.app()?;
        if let Some((name, payload)) = hook {
            let _ = app.plugins.emit(name, payload).await;
        }
        if let Some(snapshot) = attention_snapshot {
            return self
                .notifications
                .attention(
                    &snapshot,
                    required(event, "reason")?,
                    required(event, "timestamp")?,
                )
                .await;
        }
        if let Some(message) = wire::stream_message(&output) {
            app.transport.publish_event(message).await?;
        }
        match text(event, "type") {
            Some("permission_requested") => {
                app.transport
                    .publish_event(json!({"type":"agent_permission_request","payload":{"agentId":id,"request":event["request"]}}))
                    .await?;
            }
            Some("permission_resolved") => {
                app.transport
                    .publish_event(json!({"type":"agent_permission_resolved","payload":{"agentId":id,"requestId":event["requestId"],"resolution":event["resolution"]}}))
                    .await?;
            }
            _ => {}
        }
        Ok(())
    }
    async fn certify_history(cell: &Arc<AgentCell>, revision: Option<Value>) -> Result<()> {
        let timeline = cell.timeline.clone();
        tokio::task::spawn_blocking(move || {
            timeline
                .lock()
                .map_err(|_| anyhow!("Timeline lock poisoned"))?
                .certify_native_revision(revision)
        })
        .await?
    }
    pub(super) async fn close_cell(&self, id: &str, cell: &Arc<AgentCell>) -> Result<()> {
        let _mutation = cell.mutation.lock().await;
        if cell.data.lock().await.event_error.is_some() {
            // Failed-owner cleanup may still be running or may retain a process
            // whose close failed. Join it before deciding who must be closed.
            if let Some(task) = cell.task.lock().await.take() {
                let _ = task.await;
            }
        }
        let session = cell.data.lock().await.session.clone();
        let mut event_error = if let Some(session) = session {
            session.close().await?;
            if cell.data.lock().await.event_error.is_some() {
                None
            } else {
                self.drain_events(cell).await.err()
            }
        } else if cell.data.lock().await.owner_ended && !cell.cancel.is_cancelled() {
            self.drain_events(cell).await.err()
        } else {
            None
        };
        if cell.data.lock().await.event_error.is_some() {
            // Join the failed owner before committing closed, so its terminal
            // update cannot race this close or a subsequent session reload.
            event_error = None;
            if let Some(task) = cell.task.lock().await.take() {
                let _ = task.await;
            }
        }
        let store = self.subagent_store.clone();
        let parent = id.to_owned();
        let internal = cell.data.lock().await.snapshot["internal"] == true;
        let root = (!internal)
            .then(|| self.app().map(|app| app.home.join("agent-subagents")))
            .transpose()?;
        let listed = tokio::task::spawn_blocking(move || {
            let mut store = store
                .lock()
                .map_err(|_| anyhow!("Subagent lock poisoned"))?;
            match root {
                Some(root) => store.list_persisted(&root, &parent),
                None => Ok((store.list(&parent), Vec::new())),
            }
        })
        .await?;
        let (children, unreadable) = match listed {
            Err(error)
                if error
                    .downcast_ref::<timeline::SubagentStorageUnavailable>()
                    .is_some() =>
            {
                tracing::warn!(agent_id = id, %error, "Running subagents not marked canceled: storage unavailable");
                (Vec::new(), Vec::new())
            }
            listed => listed?,
        };
        for error in unreadable {
            tracing::warn!(agent_id = id, %error, "Subagent not marked canceled: descriptor unreadable");
        }
        {
            let _commit = cell.commit.lock().await;
            for child in children
                .into_iter()
                .filter(|child| child["status"] == "running")
            {
                self.apply_subagent_event(id,cell,&json!({"provider":child["provider"],"event":{"type":"upsert","id":child["id"],"status":"canceled"}}),true).await?;
            }
        }
        let mut snapshot = cell.data.lock().await.snapshot.clone();
        let interrupted = is_busy(&snapshot) || snapshot["activeForegroundTurnId"].is_string();
        if interrupted {
            snapshot["lastTurnOutcome"] = json!("turn_canceled");
        }
        snapshot["lifecycle"] = json!("closed");
        snapshot["status"] = json!("closed");
        snapshot["activeTurnId"] = Value::Null;
        snapshot["activeForegroundTurnId"] = Value::Null;
        snapshot["activeTurn"] = Value::Null;
        snapshot["pendingPermissions"] = json!([]);
        snapshot["_live"] = json!(false);
        clear_runtime_controls(&mut snapshot);
        // Releasing an idle/history-only view is not user or provider activity.
        self.commit_snapshot(cell, snapshot.clone(), interrupted)
            .await?;
        if snapshot["internal"] != true {
            let _ = self
                .app()?
                .plugins
                .emit("agent.closed", json!({"agent":hook_agent(&snapshot)}))
                .await;
        }
        self.teardown_cell(id, cell).await?;
        if let Some(error) = event_error {
            Err(error)
        } else {
            Ok(())
        }
    }
    /// Shared ownership release; callers decide whether closure is a visible
    /// lifecycle transition or a silent residency change.
    pub(super) async fn teardown_cell(&self, id: &str, cell: &Arc<AgentCell>) -> Result<()> {
        cell.cancel.cancel();
        if let Some(task) = cell.task.lock().await.take() {
            let _ = task.await;
        }
        let store = self.subagent_store.clone();
        let parent = id.to_owned();
        tokio::task::spawn_blocking(move || {
            store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .release_parent(&parent);
        })
        .await?;
        let mut agents = self.agents.write().await;
        if agents
            .get(id)
            .is_some_and(|current| Arc::ptr_eq(current, cell))
        {
            agents.remove(id);
        }
        drop(agents);
        self.app()?.mcp.revoke_agent(id).await;
        crate::allocator::release_unused();
        Ok(())
    }
    pub async fn shutdown(&self) -> Result<()> {
        self.stop_idle_unload().await?;
        self.notifications.shutdown().await?;
        self.message_delivery.shutdown().await?;
        self.closing.store(true, Ordering::Release);
        // Owned background reads end with the manager; their waiters see cancellation.
        self.preparations.abort_all();
        self.subagent_reads.abort_all();
        let agents = self
            .agents
            .read()
            .await
            .iter()
            .map(|(id, cell)| (id.clone(), cell.clone()))
            .collect::<Vec<_>>();
        let mut failure = None;
        for (id, cell) in agents {
            if let Err(error) = self.close_cell(&id, &cell).await {
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            Err(error)
        } else {
            Ok(())
        }
    }
}

fn clear_attention(snapshot: &mut Value) {
    snapshot["requiresAttention"] = json!(false);
    snapshot["attentionReason"] = Value::Null;
    snapshot["attentionTimestamp"] = Value::Null;
    snapshot["attention"] = json!({"requiresAttention":false});
}

// Only the newly registered runtime can confirm the draft was still empty.
// Do not acknowledge unrelated notifications or clear an actual turn failure.
fn clear_legacy_draft_failure(snapshot: &mut Value) {
    if snapshot["lastTurnOutcome"] == "turn_failed"
        && snapshot["lastTurnId"].is_null()
        && snapshot["lastError"].is_null()
        && snapshot["lastUserMessageAt"].is_null()
    {
        object(snapshot).remove("lastTurnOutcome");
        if snapshot["attentionReason"] == "error" {
            clear_attention(snapshot);
        }
    }
}

fn unwritten_omp_candidate(record: &Value, handle: &Value) -> bool {
    // Older records predate the native draft marker. Require positive
    // evidence of the original, idle runtime as well as an empty projection.
    let Some(id) = text(handle, "sessionId") else {
        return false;
    };
    handle["metadata"]["ompDraft"] != false
        && record["provider"] == handle["provider"]
        && record["runtimeInfo"]["sessionId"] == id
        && record.get("lastUserMessageAt") == Some(&Value::Null)
        && record["lastTurnId"].is_null()
        // Older hosts sometimes recorded an idle provider exit as a failure
        // with no turn ID, error, usage, user message or saved timeline.
        && (record["lastTurnOutcome"].is_null()
            || (record["status"] == "closed" && record["lastTurnOutcome"] == "turn_failed"
                && record["lastError"].is_null()))
        && record["lastUsage"].is_null()
        && record["activeTurn"].is_null()
        && record["labels"]["passession.fork-of"].is_null()
        && matches!(text(record, "status"), Some("idle" | "closed"))
        && text(handle, "nativeHandle").is_some_and(|file| {
            let file = Path::new(file);
            file.is_absolute()
                && file.extension().is_some_and(|ext| ext == "jsonl")
                && file
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|stem| stem.rsplit_once('_'))
                    .is_some_and(|(prefix, suffix)| !prefix.is_empty() && suffix == id)
                && uuid::Uuid::try_parse(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id)
        })
}

/// `resume_session` options. `subagentCardLogs` carries each stored
/// sub-agent card's recorded log by call ID, and `subagentCardEntries` the
/// recorded identities of that log's entries, so a provider keeps the log
/// across replay and continues live child output exactly once without
/// reading child bodies.
pub(super) fn resume_options(history: bool, timeline: &Timeline) -> Result<Value> {
    let mut options = json!({"purpose":if history { "history" } else { "interactive" }});
    if !history && let Some(revision) = timeline.native_revision() {
        options["historyCheckpoint"] = revision.clone();
    }
    let (logs, entries) = timeline.subagent_card_logs()?;
    if !logs.is_empty() {
        options["subagentCardLogs"] = Value::Object(logs);
    }
    if !entries.is_empty() {
        options["subagentCardEntries"] = Value::Object(entries);
    }
    Ok(options)
}
pub(super) fn hook_agent(snapshot: &Value) -> Value {
    json!({"id":snapshot["id"],"workspaceId":snapshot["workspaceId"],"parentAgentId":snapshot["labels"]["paseo.parent-agent-id"],"provider":snapshot["provider"],"cwd":snapshot["cwd"],"title":snapshot["title"]})
}
fn hook_stream(snapshot: &Value, event: &Value) -> Option<(&'static str, Value)> {
    let agent = || hook_agent(snapshot);
    Some(match text(event, "type")? {
        "turn_started" => (
            "agent.turn_started",
            json!({"agent":agent(),"turnId":event["turnId"]}),
        ),
        "turn_completed" => (
            "agent.turn_ended",
            json!({"agent":agent(),"turnId":event["turnId"],"timeline":[],"outcome":{"kind":"completed"}}),
        ),
        "turn_failed" => {
            let mut outcome = json!({"kind":"failed","error":{"message":event["error"]}});
            if let Some(code) = event.get("code") {
                outcome["error"]["code"] = code.clone();
            }
            (
                "agent.turn_ended",
                json!({"agent":agent(),"turnId":event["turnId"],"timeline":[],"outcome":outcome}),
            )
        }
        "turn_canceled" => {
            let mut outcome = json!({"kind":"canceled"});
            if let Some(reason) = event.get("reason") {
                outcome["reason"] = reason.clone();
            }
            (
                "agent.turn_ended",
                json!({"agent":agent(),"turnId":event["turnId"],"timeline":[],"outcome":outcome}),
            )
        }
        "permission_requested" => (
            "agent.permission_requested",
            json!({"agent":agent(),"request":event["request"]}),
        ),
        "permission_resolved" => (
            "agent.permission_resolved",
            json!({"agent":agent(),"requestId":event["requestId"],"resolution":event["resolution"]}),
        ),
        _ => return None,
    })
}

/// Drops client message `id` from the messages the provider holds unread (`queuedMessages`).
fn unqueue(snapshot: &mut Value, id: &str) {
    let Some(queued) = snapshot
        .get_mut("queuedMessages")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    queued.retain(|message| message["clientMessageId"] != id);
    if queued.is_empty() {
        object(snapshot).remove("queuedMessages");
    }
}

/// agent-manager.ts SYSTEM_ERROR_PREFIX.
pub(super) const SYSTEM_ERROR_PREFIX: &str = "[System Error]";

/// agent-manager.ts formatTurnFailedMessage.
pub(super) fn turn_failed_message(event: &Value) -> String {
    let base = event["error"].as_str().unwrap_or("").trim();
    let mut parts = vec![if base.is_empty() {
        "Provider run failed"
    } else {
        base
    }];
    let code = event["code"].as_str().map(str::trim).unwrap_or("");
    let code = (!code.is_empty()).then(|| format!("code: {code}"));
    if let Some(code) = code.as_deref() {
        parts.push(code);
    }
    let diagnostic = event["diagnostic"].as_str().map(str::trim).unwrap_or("");
    if !diagnostic.is_empty() && diagnostic != base {
        parts.push(diagnostic);
    }
    parts.join("\n\n")
}

/// Notify once on completion or entering error. A canceled attempt also goes
/// idle, but has no result to review. Preserve any earlier unread notification.
pub(super) fn transition_attention(
    previous: Option<&str>,
    snapshot: &mut Value,
) -> Option<&'static str> {
    if snapshot["internal"] == true || snapshot["requiresAttention"] == true {
        return None;
    }
    let current = text(snapshot, "lifecycle");
    let reason = if previous == Some("running")
        && current == Some("idle")
        && snapshot["lastTurnOutcome"] != "turn_canceled"
    {
        "finished"
    } else if previous != Some("error") && current == Some("error") {
        "error"
    } else {
        return None;
    };
    let timestamp = now();
    snapshot["requiresAttention"] = json!(true);
    snapshot["attentionReason"] = json!(reason);
    snapshot["attentionTimestamp"] = json!(timestamp);
    snapshot["attention"] =
        json!({"requiresAttention":true,"attentionReason":reason,"attentionTimestamp":timestamp});
    Some(reason)
}

fn native_fork_config(snapshot: &Value) -> Result<Value> {
    let source = &snapshot["config"];
    let mode = text(snapshot, "currentModeId")
        .or_else(|| text(source, "modeId"))
        .context("Cannot fork without the source agent's effective approval mode")?;
    let mut config = json!({"provider":snapshot["provider"],"cwd":snapshot["cwd"],"modeId":mode});
    for key in ["model", "thinkingOptionId"] {
        if let Some(value) = text(&snapshot["runtimeInfo"], key).or_else(|| text(source, key)) {
            config[key] = json!(value);
        }
    }
    for key in [
        "featureValues",
        "providerOptions",
        "systemPrompt",
        "mcpServers",
        "toolPolicy",
    ] {
        if let Some(value) = source.get(key) {
            config[key] = value.clone();
        }
    }
    Ok(config)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::providers::api::{AgentProvider, LaunchContext, ProviderSpec};
    use crate::providers::pi_omp::JsonlProvider;
    use crate::transport::{OutboundFrame, RequestContext};

    #[test]
    fn stream_hooks_keep_lifecycle_and_permission_payloads() {
        let snapshot = json!({
            "id":"a","workspaceId":"w","provider":"omp","cwd":"/work","title":"Title",
            "labels":{"paseo.parent-agent-id":"parent"},"config":{"systemPrompt":"private"}
        });
        let agent = json!({
            "id":"a","workspaceId":"w","parentAgentId":"parent","provider":"omp",
            "cwd":"/work","title":"Title"
        });
        assert!(hook_stream(&snapshot, &json!({"type":"timeline"})).is_none());
        assert_eq!(
            hook_stream(
                &snapshot,
                &json!({"type":"turn_failed","turnId":"turn","error":"failed","code":"fatal"}),
            ),
            Some((
                "agent.turn_ended",
                json!({"agent":agent,"turnId":"turn","timeline":[],
                    "outcome":{"kind":"failed","error":{"message":"failed","code":"fatal"}}}),
            ))
        );
        assert_eq!(
            hook_stream(
                &snapshot,
                &json!({"type":"permission_resolved","requestId":"r","resolution":{"behavior":"deny"}}),
            ),
            Some((
                "agent.permission_resolved",
                json!({"agent":agent,"requestId":"r","resolution":{"behavior":"deny"}}),
            ))
        );
    }

    #[tokio::test]
    async fn batched_timeline_publishes_source_items_and_persists_coalesced_rows() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let app = AppState::new(home.clone(), root.path().into(), std::env::current_exe()?);
        let manager = &app.agents;
        manager
            .storage
            .get_or_init(|| async { AgentStorage::new(home) })
            .await;
        let id = "00000000-0000-4000-8000-000000000094";
        let timestamp = "2026-01-01T00:00:00.000Z";
        let (cell, _receiver) = manager
            .make_cell(
                id,
                json!({
                    "id":id,"provider":"omp","cwd":root.path(),"config":{},
                    "createdAt":timestamp,"updatedAt":timestamp
                }),
                true,
            )
            .await?;
        {
            let mut data = cell.data.lock().await;
            data.ready = true;
            data.snapshot["lifecycle"] = json!("running");
            data.snapshot["activeTurnId"] = json!("turn");
        }
        let mut observed = manager.subscribe_events();
        let items = [
            json!({"type":"assistant_message","text":"first "}),
            json!({"type":"assistant_message","text":"second"}),
            json!({"type":"tool_call","callId":"job","name":"bash","status":"running",
                "detail":{"type":"plain_text","text":"x".repeat(65_537)}}),
            json!({"type":"tool_call","callId":"job","name":"bash","status":"completed"}),
        ];
        let events = items
            .iter()
            .map(|item| json!({"type":"timeline","provider":"omp","item":item,"timestamp":timestamp}))
            .collect();
        manager.apply_timeline_batch(id, &cell, events).await?;
        assert_eq!(observed.try_recv()?["type"], "agent_state");
        let mut contents = Vec::new();
        for (index, item) in items.into_iter().enumerate() {
            let message = observed.try_recv()?;
            let item = timeline::limit_item_content(item);
            assert_eq!(message["type"], "agent_stream");
            assert_eq!(message["seq"], json!(index + 1));
            assert_eq!(message["timestamp"], timestamp);
            assert_eq!(
                message["event"],
                json!({
                    "type":"timeline","provider":"omp","item":item,"timestamp":timestamp,"turnId":"turn"
                })
            );
            contents.push(item);
        }
        assert!(observed.try_recv().is_err());
        let disk = Timeline::load(&manager.timeline_path(id)?, id)?;
        let rows = disk.all_rows()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["item"]["text"], "first second");
        assert_eq!(rows[0]["seqEnd"], 2);
        assert_eq!(rows[1]["item"]["status"], "completed");
        assert_eq!(rows[1]["item"]["detail"], contents[2]["detail"]);
        assert_eq!(rows[1]["seqEnd"], 4);
        Ok(())
    }

    #[cfg(unix)]
    async fn omp_control_fixture(
        import_session_id: Option<&str>,
    ) -> Result<(tempfile::TempDir, Arc<AppState>, String)> {
        use crate::providers::pi_omp::fixture_provider_spec;
        let root = tempfile::tempdir()?;
        let home = root.path().join("daemon");
        let fixture = fixture_provider_spec(root.path());
        let app = AppState::new(home.clone(), root.path().into(), std::env::current_exe()?);
        app.config
            .initialize_with_overrides(&json!({"listen":"127.0.0.1:0"}))
            .await?;
        app.transport.prepare().await?;
        app.agents
            .storage
            .get_or_init(|| async { AgentStorage::new(home.clone()) })
            .await;
        app.agents
            .receipts
            .get_or_init(|| async { super::super::receipts::MessageReceipts::new(home) })
            .await;
        app.providers.apply_config(&json!({"providerOverrides":{
            (fixture.id.as_str()): {"extends":"omp","label":"Fixture OMP","enabled":true,"command":fixture.command,"env":fixture.env}
        }}), &json!({})).await?;
        let workspace = app.projects.resolve_workspace(root.path()).await?;
        let native = root.path().join("source.jsonl");
        let session_id = import_session_id.unwrap_or("source");
        let handle = import_session_id.map_or_else(|| json!(native), |id| json!(id));
        tokio::fs::write(&native, format!("{}\n{}\n",
            json!({"type":"session","version":3,"id":session_id,"cwd":root.path(),"timestamp":"2026-01-01T00:00:00.000Z"}),
            json!({"type":"message","id":"question","parentId":null,"message":{"role":"user","content":"previous question"}})
        )).await?;
        let imported = app
            .agents
            .import_session_with_config(
                json!({"provider":fixture.id,"cwd":root.path(),"providerHandleId":handle,"workspaceId":workspace["workspaceId"]}),
                json!({"provider":fixture.id,"cwd":root.path(),"modeId":"ask","model":"kiro/one",
                    "providerOptions":{"sessionDir":root.path()}}),
            )
            .await?;
        let id = required(&imported, "id")?.to_owned();
        Ok((root, app, id))
    }

    #[test]
    fn omp_draft_upgrade_requires_positive_identity_and_no_activity() {
        let id = "019a9796-217f-7000-8000-ac4deb3aae4d";
        let file = std::env::temp_dir().join(format!("2026-01-01T00-00-00-000Z_{id}.jsonl"));
        let mut handle =
            json!({"provider":"custom-omp","sessionId":id,"nativeHandle":file,"metadata":{}});
        let record = json!({"provider":"custom-omp","runtimeInfo":{"sessionId":id},"status":"closed","lastUserMessageAt":null});
        assert!(unwritten_omp_candidate(&record, &handle));
        let mut legacy = record.clone();
        legacy["lastTurnOutcome"] = json!("turn_failed");
        assert!(unwritten_omp_candidate(&legacy, &handle));
        legacy["lastError"] = json!("Model request failed");
        assert!(!unwritten_omp_candidate(&legacy, &handle));
        for changed in [
            json!({"lastUserMessageAt":"2026-01-01T00:00:00Z"}),
            json!({"lastTurnOutcome":"turn_canceled"}),
            json!({"lastTurnId":"first"}),
            json!({"lastUsage":{"outputTokens":1}}),
            json!({"status":"running"}),
            json!({"labels":{"passession.fork-of":"source"}}),
            json!({"runtimeInfo":{"sessionId":"different"}}),
        ] {
            let mut used = record.clone();
            merge(&mut used, &changed);
            assert!(!unwritten_omp_candidate(&used, &handle), "{changed}");
        }
        handle["metadata"]["ompDraft"] = json!(false);
        assert!(!unwritten_omp_candidate(&record, &handle));
        handle["metadata"]["ompDraft"] = json!(true);
        handle["nativeHandle"] = json!(std::env::temp_dir().join("another.jsonl"));
        assert!(!unwritten_omp_candidate(&record, &handle));
    }

    #[test]
    fn restored_draft_drops_only_the_spurious_exit_badge() {
        let failed = json!({"lastTurnOutcome":"turn_failed","attentionReason":"error",
            "attentionTimestamp":"2026-01-01T00:00:00Z","requiresAttention":true,
            "attention":{"requiresAttention":true,"attentionReason":"error"}});
        let mut draft = failed.clone();
        clear_legacy_draft_failure(&mut draft);
        assert!(draft["lastTurnOutcome"].is_null());
        assert_eq!(draft["requiresAttention"], false);
        assert_eq!(draft["attention"]["requiresAttention"], false);
        assert!(draft["attentionTimestamp"].is_null());
        let mut real = failed.clone();
        real["lastTurnId"] = json!("submitted");
        clear_legacy_draft_failure(&mut real);
        assert_eq!(real["lastTurnOutcome"], "turn_failed");
        assert_eq!(real["attentionReason"], "error");

        let mut permission = failed;
        permission["attentionReason"] = json!("permission");
        clear_legacy_draft_failure(&mut permission);
        assert_eq!(permission["requiresAttention"], true);
        assert_eq!(permission["attentionReason"], "permission");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_missing_used_journal_keeps_saved_projection_and_can_retry() -> Result<()> {
        let (root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        manager.close_cell(&id, &manager.cell(&id).await?).await?;
        let path = root.path().join("source.jsonl");
        let removed = root.path().join("moved.jsonl");
        tokio::fs::rename(&path, &removed).await?;
        let error = manager.resume(&id, json!({}), false).await.unwrap_err();
        assert!(
            error.to_string().starts_with("OMP_HISTORY_UNAVAILABLE:"),
            "{error}"
        );
        let page = manager
            .observe_timeline(&id, &json!({"direction":"tail","limit":10}))
            .await?;
        assert!(
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["item"]["text"] == "previous question")
        );
        assert!(!path.exists());
        tokio::fs::rename(&removed, &path).await?;
        let resumed = manager.resume(&id, json!({}), false).await?;
        assert_eq!(resumed["persistence"]["sessionId"], "source");
        manager.close_cell(&id, &manager.cell(&id).await?).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_live_reload_keeps_the_latest_approval_mode_after_a_cold_resume() -> Result<()> {
        let (_root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        manager.close_cell(&id, &manager.cell(&id).await?).await?;
        let resumed = manager.resume(&id, json!({}), false).await?;
        assert_eq!(resumed["currentModeId"], "ask");
        for mode in ["write", "ask"] {
            manager
                .control(&owner, &id, "set_mode", json!({"modeId":mode}))
                .await?;
            let reopened = manager.reload(&id, json!({}), false).await?;
            assert_eq!(reopened["currentModeId"], mode);
            assert_eq!(reopened["persistence"]["metadata"]["modeId"], mode);
            assert_eq!(
                reopened["persistence"]["sessionId"],
                resumed["persistence"]["sessionId"]
            );
        }
        manager.close_cell(&id, &manager.cell(&id).await?).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_cold_model_recovery_preserves_history_and_the_explicit_choice() -> Result<()> {
        let (root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        let cell = manager.cell(&id).await?;
        manager.close_cell(&id, &cell).await?;
        let native = root.path().join("source.jsonl");
        let original = tokio::fs::read(&native).await?;
        tokio::fs::write(root.path().join("kiro-removed"), "").await?;

        // Only the original OMP JSONL survives; no cached Passession timeline.
        tokio::fs::remove_file(manager.timeline_path(&id)?).await?;
        let mut events = manager.subscribe_events();
        let page = manager.saved_timeline(&id, &json!({})).await?;
        assert_eq!(page["historySource"], "saved");
        assert!(
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["item"]["text"] == "previous question")
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = events.recv().await.unwrap();
                let preparation = &event["agent"]["preparation"];
                if preparation["status"] == "failed" {
                    assert_eq!(preparation["recovery"], "select_model");
                    break;
                }
            }
        })
        .await?;
        let owner = json!({"kind":"owner"});
        assert!(
            manager
                .control(
                    &owner,
                    &id,
                    "set_model",
                    json!({"modelId":"unavailable/two"})
                )
                .await
                .is_err()
        );
        assert_eq!(tokio::fs::read(&native).await?, original);
        let selected = manager
            .control(
                &owner,
                &id,
                "set_model",
                json!({"modelId":"replacement/one"}),
            )
            .await?;
        assert_eq!(selected["agent"]["runtimeInfo"]["model"], "replacement/one");
        assert_eq!(
            selected["agent"]["persistence"]["nativeHandle"],
            json!(native)
        );
        let cell = manager.cell(&id).await?;
        manager.close_cell(&id, &cell).await?;
        let resumed = manager.resume(&id, json!({}), false).await?;
        assert_eq!(resumed["config"]["model"], "replacement/one");
        assert!(tokio::fs::read(&native).await?.starts_with(&original));
        let cell = manager.cell(&id).await?;
        manager.close_cell(&id, &cell).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_import_by_uuid_replays_the_resolved_file() -> Result<()> {
        let (_root, app, id) =
            omp_control_fixture(Some("01a228e8-d978-7072-be9b-ceb65a12dc50")).await?;
        let manager = &app.agents;
        let items = manager.timeline_items(&id).await?;
        assert!(items.iter().any(|item| item["text"] == "previous question"));
        let cell = manager.cell(&id).await?;
        manager.close_cell(&id, &cell).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_cycle_publishes_the_next_prompt_settings_before_acknowledging() -> Result<()> {
        let (_root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        for (command, field, expected) in [
            ("/next-model", "model", "openai-codex/one"),
            ("/next-thinking", "thinkingOptionId", "high"),
            ("/NEXT-THINKING", "thinkingOptionId", "auto"),
        ] {
            manager
                .send_immediate(
                    &json!({"kind":"owner"}),
                    &id,
                    json!({"prompt":command, "clientMessageId":command}),
                )
                .await?;
            let snapshot = manager.agent_snapshot(&id).await?.unwrap();
            assert_eq!(snapshot["config"][field], expected);
            assert_eq!(snapshot["runtimeInfo"][field], expected);
        }
        manager.close_cell(&id, &manager.cell(&id).await?).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_command_notification_excludes_attached_history() -> Result<()> {
        let (_root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        let sent = manager
            .send_immediate(
                &json!({"kind":"owner"}),
                &id,
                json!({"text":"/next-thinking","clientMessageId":"with-history",
                    "attachments":[{"type":"text","contextKind":"chat_history","text":"previous conversation"}]}),
            )
            .await?;
        assert_eq!(sent["disposition"], "out_of_band");
        let items = manager.timeline_items(&id).await?;
        let notice = items
            .iter()
            .find(|item| item["clientMessageId"] == "with-history")
            .unwrap();
        assert_eq!(notice["message"], "/next-thinking");
        assert!(items.iter().any(|item| {
            item["level"] == "error"
                && item["message"]
                    .as_str()
                    .is_some_and(|msg| msg.contains("without attachments"))
        }));
        manager.close_cell(&id, &manager.cell(&id).await?).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_reload_updates_the_context_before_accepting_the_next_prompt() -> Result<()> {
        let (root, app, id) = omp_control_fixture(None).await?;
        std::fs::write(root.path().join("reload-supported"), "")?;
        let manager = &app.agents;
        let sent = manager
            .send_immediate(
                &json!({"kind":"owner"}),
                &id,
                json!({"prompt":"/reload keep","clientMessageId":"hold"}),
            )
            .await?;
        assert_eq!(sent["disposition"], "out_of_band");
        let items = manager.timeline_items(&id).await?;
        assert!(
            items
                .iter()
                .any(|item| item["message"] == "/reload keep" && item["clientMessageId"] == "hold")
        );
        assert!(items.iter().any(|item| item["type"] == "notification"
            && item["message"] == "Held for the warm prompt cache."));
        assert!(manager.agent_snapshot(&id).await?.unwrap()["activeTurnId"].is_null());
        manager.close_cell(&id, &manager.cell(&id).await?).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_operator_messages_preserve_delegation_until_explicit_interrupt() -> Result<()> {
        let (_root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let first = manager
            .send(&owner, &id, json!({"text":"queue fixture"}))
            .await?;
        let child = staged_cell(&app, "managed-worker").await;
        manager.release_event_stage(&child).await?;
        child.data.lock().await.snapshot["labels"] = json!({"paseo.parent-agent-id":id});
        let delegation = manager.notifications.delegation_id(&id).await;
        for input in [
            json!({"text":"a detail","messageId":"default"}),
            json!({"text":"another detail","activeTurnBehavior":"steer","messageId":"mobile"}),
        ] {
            let sent = manager.send(&owner, &id, input).await?;
            assert_eq!(sent["disposition"], "steered");
            assert_eq!(
                manager.agent_snapshot(&id).await?.unwrap()["activeTurnId"],
                first["turnId"]
            );
            assert!(
                manager
                    .notifications
                    .track_local(&id, "managed-worker", &delegation)
                    .await
            );
            assert_eq!(
                child.data.lock().await.snapshot["activeTurnId"],
                "live-turn"
            );
        }
        let rejected = manager
            .send(&owner, &id, json!({"text":"refuse"}))
            .await
            .unwrap_err();
        assert!(
            rejected
                .to_string()
                .contains("Rejected by the native input handler")
        );
        assert_eq!(
            manager.agent_snapshot(&id).await?.unwrap()["activeTurnId"],
            first["turnId"]
        );
        assert_eq!(
            child.data.lock().await.snapshot["activeTurnId"],
            "live-turn"
        );
        let replaced = manager
            .send(
                &owner,
                &id,
                json!({
                    "text":"queue fixture","activeTurnBehavior":"interrupt"
                }),
            )
            .await?;
        assert_ne!(replaced["turnId"], first["turnId"]);
        assert_eq!(
            child.data.lock().await.snapshot["lastTurnOutcome"],
            "turn_canceled"
        );
        child.cancel.cancel();
        child.task.lock().await.take().unwrap().await?;
        manager.close_cell(&id, &manager.cell(&id).await?).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_operator_builtins_and_rejections_never_replace_the_running_turn() -> Result<()> {
        let (root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let first = manager
            .send(&owner, &id, json!({"text":"queue fixture"}))
            .await?;
        // The ordered steer ACK fences the fixture's user message.
        manager
            .send(&owner, &id, json!({"text":"keep working"}))
            .await?;
        std::fs::write(root.path().join("new-builtin"), "")?;
        for (command, expected) in [
            ("/mcp reload", Some("MCP runtime reload requested.")),
            ("/MCP:list", Some("Configured MCP servers")),
            ("/ft keep  spacing", Some("Future command executed")),
            ("/future task", None),
            ("/future agent", None),
            ("/future silent", None),
        ] {
            let sent = manager.send(&owner, &id, json!({
                "text":command,"messageId":command,"activeTurnBehavior":"interrupt","sessionMode":"write"
            })).await?;
            assert_eq!(sent["receipt"]["result"]["disposition"], "out_of_band");
            let items = manager.timeline_items(&id).await?;
            if let Some(reply) = expected {
                assert!(items.iter().any(|item| item["type"] == "notification"
                    && item["metadata"]["outOfBand"] == true
                    && item["message"] == reply));
            }
            assert!(
                !items.iter().any(|item| item["level"] == "error"),
                "{command}"
            );
            let snapshot = manager.agent_snapshot(&id).await?.unwrap();
            assert_eq!(snapshot["activeTurnId"], first["turnId"]);
            assert_eq!(snapshot["currentModeId"], "ask");
        }
        for (command, reason) in [
            ("/unknown", "did not advertise"),
            ("/kiro-accounts", "did not advertise"),
            ("/relocate elsewhere", "working directory"),
            ("/mcp fail", "MCP runtime refused reload"),
        ] {
            manager
                .send(&owner, &id, json!({"text":command,"messageId":command}))
                .await?;
            assert!(
                manager.timeline_items(&id).await?.iter().any(|item| {
                    item["metadata"]["clientMessageId"] == command
                        && item["level"] == "error"
                        && item["message"]
                            .as_str()
                            .is_some_and(|text| text.contains(reason))
                }),
                "{command}"
            );
        }
        let sent = manager
            .send(&owner, &id, json!({"text":"still working?"}))
            .await?;
        assert_eq!(sent["disposition"], "steered");
        assert_eq!(
            manager.agent_snapshot(&id).await?.unwrap()["activeTurnId"],
            first["turnId"]
        );
        manager.close_cell(&id, &manager.cell(&id).await?).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_operator_clear_publishes_the_marker_before_acknowledging() -> Result<()> {
        let (_root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        let sent = manager
            .send_immediate(
                &json!({"kind":"owner"}),
                &id,
                json!({"prompt":"/clear","clientMessageId":"clear-control"}),
            )
            .await?;
        assert_eq!(sent["disposition"], "out_of_band");
        let items = manager.timeline_items(&id).await?;
        assert_eq!(
            items.last().unwrap(),
            &json!({"type":"compaction","status":"completed","trigger":"clear"})
        );
        let cell = manager.cell(&id).await?;
        manager.close_cell(&id, &cell).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_btw_leaves_the_first_main_prompt_its_title_and_approval_mode() -> Result<()> {
        let (_root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        let cell = manager.ensure_loaded(&id).await?;
        manager
            .update_snapshot(&cell, |snapshot| {
                snapshot["title"] = Value::Null;
                snapshot["lastUserMessageAt"] = Value::Null;
                Ok(())
            })
            .await?;
        let owner = json!({"kind":"owner"});
        manager
            .send_immediate(
                &owner,
                &id,
                json!({"text":"/BTW why?","sessionMode":"full","messageId":"side-first"}),
            )
            .await?;
        manager
            .send_immediate(&owner, &id, json!({"text":"/btw-stop"}))
            .await?;
        let items = manager.timeline_items(&id).await?;
        assert!(items.iter().any(|item| {
            item["metadata"]["source"] == "omp_btw" && item["status"] == "canceled"
        }));
        let snapshot = manager.agent_snapshot(&id).await?.unwrap();
        assert!(snapshot["title"].is_null());
        assert_eq!(snapshot["config"]["modeId"], "ask");
        manager
            .send_immediate(&owner, &id, json!({"text":"queue fixture"}))
            .await?;
        let snapshot = manager.agent_snapshot(&id).await?.unwrap();
        assert_eq!(snapshot["title"], "queue fixture");
        manager.close_cell(&id, &cell).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_btw_keeps_one_card_across_a_foreground_start_and_stops_only_the_side_turn()
    -> Result<()> {
        let (_root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let ask = manager
            .send_immediate(
                &owner,
                &id,
                json!({"prompt":"/btw why  now?","clientMessageId":"aside"}),
            )
            .await?;
        assert_eq!(ask["disposition"], "out_of_band");
        assert!(manager.agent_snapshot(&id).await?.unwrap()["activeTurnId"].is_null());
        manager
            .send_immediate(
                &owner,
                &id,
                json!({"prompt":"queue fixture","clientMessageId":"main"}),
            )
            .await?;
        let active = manager.agent_snapshot(&id).await?.unwrap()["activeTurnId"].clone();
        assert!(active.is_string());
        manager
            .send_immediate(
                &owner,
                &id,
                json!({"text":"/btw-stop omp-btw:stale:0","messageId":"stale-stop"}),
            )
            .await?;
        let items = manager.timeline_items(&id).await?;
        assert!(items.iter().any(|item| {
            item["level"] == "error"
                && item["metadata"]["outOfBand"] == true
                && item["metadata"]["clientMessageId"] == "stale-stop"
                && item["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("no longer running"))
        }));
        let running = items
            .iter()
            .find(|item| item["metadata"]["source"] == "omp_btw")
            .unwrap();
        assert_eq!(running["status"], "running");
        let command = format!("/btw-stop {}", required(running, "callId")?);
        let stop = manager.send_immediate(&owner, &id,
            json!({"prompt":command,"clientMessageId":"stop-aside","activeTurnBehavior":"interrupt"})).await?;
        assert_eq!(stop["disposition"], "out_of_band");
        assert_eq!(
            manager.agent_snapshot(&id).await?.unwrap()["activeTurnId"],
            active
        );
        let items = manager.timeline_items(&id).await?;
        let mut answers = items
            .iter()
            .filter(|i| i["metadata"]["source"] == "omp_btw");
        let answer = answers.next().unwrap();
        assert_eq!(answer["status"], "canceled");
        assert_eq!(answer["detail"]["text"], "partial answer");
        assert_eq!(answer["detail"]["label"], "why  now?");
        assert!(answers.next().is_none());
        assert!(!items.iter().any(|i| i["type"] == "user_message"
            && i["text"].as_str().is_some_and(|s| s.starts_with("/btw"))));
        manager.close_cell(&id, &manager.cell(&id).await?).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_operator_queue_submission_and_reply_survive_reload() -> Result<()> {
        let (root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        let mut events = manager.subscribe_events();
        let sent = manager
            .send_immediate(
                &json!({"kind":"owner"}),
                &id,
                json!({
                    "prompt":"/queue", "clientMessageId":"queue-control",
                }),
            )
            .await?;
        assert_eq!(sent["disposition"], "out_of_band");
        let wait = async {
            loop {
                let event = events.recv().await?;
                if event["agentId"] == id
                    && event["event"]["item"]["message"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("OMP queue ("))
                {
                    anyhow::ensure!(event["event"]["item"]["type"] == "notification");
                    return Ok::<_, anyhow::Error>(());
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait).await??;
        // Force authoritative replay; merely retaining the old projection must fail.
        use tokio::io::AsyncWriteExt as _;
        let mut file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(root.path().join("source.jsonl"))
            .await?;
        file.write_all(format!("{}\n", json!({
            "type":"message","id":"answer","parentId":"question",
            "message":{"role":"assistant","responseId":"answer","content":[{"type":"text","text":"new from native history"}]}
        })).as_bytes()).await?;
        drop(file);
        let reloaded = manager.reload(&id, json!({}), true).await?;
        assert_eq!(reloaded["historySync"]["status"], "complete");
        let cell = manager.cell(&id).await?;
        let notices = cell
            .read_timeline(|timeline| {
                Ok(timeline
                    .all_rows()?
                    .into_iter()
                    .map(|row| row["item"].clone())
                    .collect::<Vec<_>>())
            })
            .await?;
        assert!(
            notices
                .iter()
                .any(|item| item["clientMessageId"] == "queue-control"
                    && item["message"] == "/queue")
        );
        assert!(notices.iter().any(|item| {
            item["message"]
                .as_str()
                .is_some_and(|text| text.starts_with("OMP queue ("))
        }));
        assert!(
            notices
                .iter()
                .any(|item| item["text"] == "new from native history")
        );
        manager.close_cell(&id, &cell).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_agent_slash_payload_is_delivered_with_sender_provenance() -> Result<()> {
        let (_root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        let caller = "00000000-0000-4000-8000-000000000064";
        // The sender only needs a managed identity; no provider or event owner
        // is needed for this send.
        manager
            .make_cell(
                caller,
                json!({
                    "id":caller,"provider":"mock","internal":true,"config":{}
                }),
                true,
            )
            .await?;
        let mut events = manager.subscribe_events();
        manager
            .send(
                &json!({"kind":"agent","agentId":caller}),
                &id,
                json!({
                    "prompt":"/queue", "messageId":"queued-slash", "notifyOnFinish":false,
                }),
            )
            .await?;
        tokio::time::timeout(
            Duration::from_secs(5),
            manager
                .message_delivery
                .wait_for_dispatch(&id, CancellationToken::new()),
        )
        .await
        .context("Waiting for queued dispatch")?
        .context("Delivering the queued agent prompt")?;
        let wait = async {
            let mut reached_native = false;
            loop {
                let event = events.recv().await?;
                if event["agentId"] != id {
                    continue;
                }
                if event["event"]["type"] == "turn_failed" {
                    bail!(
                        "Fixture rejected the agent prompt: {}",
                        event["event"]["error"]
                    );
                }
                if event["event"]["item"]["message"] == "Native fixture received the agent envelope"
                {
                    reached_native = true;
                }
                if event["event"]["type"] == "turn_completed" {
                    anyhow::ensure!(
                        reached_native,
                        "The native fixture never saw the source envelope"
                    );
                    return Ok::<_, anyhow::Error>(());
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(7), wait)
            .await
            .context("The native OMP fixture did not complete the agent message turn")??;
        let cell = manager.cell(&id).await?;
        let items = manager.timeline_items(&id).await?;
        assert!(
            items
                .iter()
                .any(|item| item["agentMessage"]["text"] == "/queue"
                    && item["agentMessage"]["sender"]["id"] == caller)
        );
        assert!(!items.iter().any(|item| {
            item["message"]
                .as_str()
                .is_some_and(|text| text.starts_with("OMP queue ("))
        }));
        manager.message_delivery.shutdown().await?;
        manager.close_cell(&id, &cell).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[test]
    fn omp_native_fork_inherits_effective_mode_and_missing_descriptor_settings() -> Result<()> {
        let mut snapshot = json!({
            "provider":"omp","cwd":"/work","currentModeId":"ask",
            "runtimeInfo":{"model":"effective/model","thinkingOptionId":"high"},
            "config":{"modeId":"full","model":"old/model","thinkingOptionId":"low",
                "featureValues":{"fast_mode":true},"providerOptions":{"smolModel":"some/model"},
                "title":"source only","internal":true}
        });
        let inherited = native_fork_config(&snapshot)?;
        assert_eq!(
            inherited,
            json!({
                "provider":"omp","cwd":"/work","modeId":"ask",
                "model":"effective/model","thinkingOptionId":"high",
                "featureValues":{"fast_mode":true},"providerOptions":{"smolModel":"some/model"}
            })
        );
        snapshot["currentModeId"] = Value::Null;
        snapshot["config"]["modeId"] = json!("write");
        assert_eq!(native_fork_config(&snapshot)?["modeId"], "write");
        snapshot["config"]["modeId"] = Value::Null;
        assert!(native_fork_config(&snapshot).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omp_native_fork_opens_with_inherited_restrictions() -> Result<()> {
        let (root, app, id) = omp_control_fixture(None).await?;
        let manager = &app.agents;
        let source = manager.cell(&id).await?;
        manager
            .update_snapshot(&source, |snapshot| {
                // Force effective mode/thinking to differ from stale saved settings.
                assert_eq!(snapshot["currentModeId"], "ask");
                snapshot["config"]["modeId"] = json!("full");
                snapshot["config"]["thinkingOptionId"] = json!("high");
                snapshot["config"]["featureValues"]["fast_mode"] = json!(true);
                Ok(())
            })
            .await?;
        let file = root.path().join("imported-fork.jsonl");
        // Minimal valid native descriptor: it does not restore mode, model, thinking or features.
        tokio::fs::write(
            &file,
            format!(
                "{}\n",
                json!({
                    "type":"session","version":3,"id":"imported-fork","cwd":root.path(),
                    "timestamp":"2026-01-01T00:00:00.000Z"
                })
            ),
        )
        .await?;
        let mut events = manager.subscribe_events();
        source
            .sink
            .emit(json!({"type":"omp_fork_ready","provider":"configured-omp","sessionFile":file}))
            .await?;
        let wait = async {
            loop {
                let event = events.recv().await?;
                if event["agentId"] == id
                    && let Some(message) = event["event"]["item"]["message"].as_str()
                {
                    if message.starts_with("Forked this conversation") {
                        return Ok::<_, anyhow::Error>(());
                    }
                    if message.starts_with("Could not open the fork") {
                        bail!("{message}");
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait).await??;
        let child = manager
            .list_snapshots()
            .await?
            .into_iter()
            .find(|snapshot| snapshot["persistence"]["sessionId"] == "imported-fork")
            .context("fork was not imported as a managed agent")?;
        assert_eq!(child["labels"]["passession.fork-of"], id);
        assert_eq!(child["currentModeId"], "ask");
        assert_eq!(child["runtimeInfo"]["model"], "kiro/one");
        assert_eq!(child["runtimeInfo"]["thinkingOptionId"], "low");
        assert!(
            child["features"]
                .as_array()
                .unwrap()
                .iter()
                .any(|feature| { feature["id"] == "fast_mode" && feature["value"] == true })
        );
        let child_id = required(&child, "id")?;
        manager
            .close_cell(child_id, &manager.cell(child_id).await?)
            .await?;
        manager.close_cell(&id, &source).await?;
        app.providers.catalogs.shutdown().await;
        app.transport.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn provider_environment_selects_private_home_before_session_overrides() {
        let root = tempfile::tempdir().unwrap();
        let private_home = root.path().join("provider-home");
        std::fs::create_dir(&private_home).unwrap();
        std::fs::write(private_home.join("selection"), "provider configuration").unwrap();
        let app = AppState::new(
            root.path().join("daemon-home"),
            root.path().into(),
            std::env::current_exe().unwrap(),
        );
        // Register the real provider configuration without launching discovery
        // or a model. The filesystem consumer distinguishes the selected HOME
        // from the daemon's inherited HOME without reading any user files.
        app.providers.catalogs.shutdown().await;
        app.providers
            .apply_config(
                &json!({"providerOverrides":{"pi":{"env":{
                    "HOME":private_home.to_str().unwrap(),
                    "PSESS_AGENT_ID":"configured-id"
                }}}}),
                &json!({}),
            )
            .await
            .unwrap();
        for internal in [false, true] {
            let id = "00000000-0000-4000-8000-000000000045";
            let context = app
                .agents
                .history_context(
                    id,
                    &json!({"provider":"pi","internal":internal,"cwd":root.path()}),
                    None,
                )
                .await
                .unwrap();
            let env = context.env;
            assert_eq!(Path::new(&env["HOME"]), private_home.as_path());
            assert_eq!(
                std::fs::read_to_string(Path::new(&env["HOME"]).join("selection")).unwrap(),
                "provider configuration"
            );
            assert_eq!(env["PSESS_AGENT_ID"], id);
            assert_eq!(Path::new(&env["PSESS_AGENT_CWD"]), root.path());
        }
    }

    pub(in crate::agent) async fn staged_cell(app: &Arc<AppState>, id: &str) -> Arc<AgentCell> {
        staged_cell_with_config(app, id, json!({})).await
    }

    pub(in crate::agent) async fn staged_cell_with_config(
        app: &Arc<AppState>,
        id: &str,
        config: Value,
    ) -> Arc<AgentCell> {
        let manager = &app.agents;
        let snapshot = json!({
            "id":id,"provider":"mock","internal":true,
            "config":{},"updatedAt":now(),"requiresAttention":false
        });
        let (cell, receiver) = manager.make_cell(id, snapshot, true).await.unwrap();
        let session = crate::providers::development::DevelopmentProvider::new("mock")
            .unwrap()
            .create_session(
                config,
                LaunchContext {
                    agent_id: id.into(),
                    home: app.home.clone(),
                    executable: app.executable.clone(),
                    env: BTreeMap::new(),
                    mcp_servers: json!({}),
                    tool_catalog: json!([]),
                    tool_manifest: json!([]),
                    tool_executor: None,
                    cancel: cell.cancel.child_token(),
                },
                json!({}),
                cell.sink.clone(),
            )
            .await
            .unwrap();
        {
            let mut data = cell.data.lock().await;
            data.session = Some(session);
            data.ready = true;
            data.snapshot["lifecycle"] = json!("running");
            data.snapshot["status"] = json!("running");
            data.snapshot["activeTurnId"] = json!("live-turn");
            data.snapshot["activeForegroundTurnId"] = json!("live-turn");
            data.snapshot["activeTurn"] = json!({"turnId":"live-turn"});
        }
        *cell.task.lock().await = Some(manager.start_events(id, &cell, receiver));
        manager.begin_event_stage(&cell).await.unwrap();
        cell
    }

    #[tokio::test]
    async fn omp_extension_ui_replaces_removes_and_isolates_live_cells() {
        use crate::providers::pi_omp::Mapper;
        let root = tempfile::tempdir().unwrap();
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe().unwrap(),
        );
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000095";
        let sibling_id = "00000000-0000-4000-8000-000000000096";
        let cell = staged_cell(&app, id).await;
        let sibling = staged_cell(&app, sibling_id).await;
        manager.release_event_stage(&cell).await.unwrap();
        manager.release_event_stage(&sibling).await.unwrap();
        let before = cell.data.lock().await.snapshot["updatedAt"].clone();
        let mut events = manager.subscribe_events();
        let mut mapper = Mapper::new("omp", "mock");
        for (target, input) in [
            (
                &cell,
                json!({"method":"setStatus","statusKey":"shared","statusText":"first"}),
            ),
            (
                &cell,
                json!({"method":"setStatus","statusKey":"shared","statusText":"latest"}),
            ),
            (
                &cell,
                json!({"method":"setStatus","statusKey":"shared","statusText":"latest"}),
            ),
            (
                &sibling,
                json!({"method":"setStatus","statusKey":"shared","statusText":"sibling"}),
            ),
            (
                &cell,
                json!({"method":"setWidget","widgetKey":"shared","widgetLines":["above"]}),
            ),
            (
                &cell,
                json!({"method":"setWidget","widgetKey":"shared","widgetLines":["below"],"widgetPlacement":"belowEditor"}),
            ),
            (
                &cell,
                json!({"method":"setWidget","widgetKey":"other","widgetLines":["kept"]}),
            ),
            (&cell, json!({"method":"setStatus","statusKey":"shared"})),
            (
                &cell,
                json!({"method":"setWidget","widgetKey":"shared","widgetLines":null}),
            ),
        ] {
            let mut input = input;
            input["type"] = json!("extension_ui_request");
            for event in mapper.map(&input) {
                target.sink.emit(event).await.unwrap();
            }
            manager.drain_events(target).await.unwrap();
        }
        let mut latest = Vec::new();
        while let Ok(event) = events.try_recv() {
            assert_eq!(event["type"], "agent_state");
            if event["agent"]["id"] == id {
                latest.push(wire::snapshot_payload(&event["agent"]));
            }
        }
        assert_eq!(latest.len(), 7, "identical patches publish nothing");
        let chrome = "/runtimeInfo/extra/ompExtensionUi";
        assert_eq!(
            latest[1].pointer(chrome).unwrap()["statuses"],
            json!({"shared":"latest"})
        );
        assert_eq!(
            latest[3].pointer(chrome).unwrap()["widgets"],
            json!({
                "shared":{"placement":"belowEditor","lines":["below"]}
            })
        );
        assert_eq!(
            latest[6].pointer(chrome).unwrap(),
            &json!({
                "widgets":{"other":{"placement":"aboveEditor","lines":["kept"]}}
            })
        );
        assert_eq!(latest[6]["updatedAt"], before);
        assert_eq!(
            wire::snapshot_payload(&sibling.data.lock().await.snapshot)
                .pointer(chrome)
                .unwrap(),
            &json!({"statuses":{"shared":"sibling"}})
        );
        assert_eq!(
            manager
                .observe_timeline(id, &json!({"limit":0}))
                .await
                .unwrap()["rows"],
            json!([])
        );
        manager
            .apply_event(
                id,
                &cell,
                json!({"type":"omp_extension_ui","replacement":null}),
                true,
            )
            .await
            .unwrap();
        assert!(
            wire::snapshot_payload(&cell.data.lock().await.snapshot)
                .pointer(chrome)
                .is_some()
        );
        cell.sink
            .emit(json!({"type":"turn_completed","provider":"mock","turnId":"live-turn"}))
            .await
            .unwrap();
        manager.drain_events(&cell).await.unwrap();
        assert!(
            wire::snapshot_payload(&cell.data.lock().await.snapshot)
                .pointer(chrome)
                .is_some()
        );
        cell.sink
            .emit(
                json!({"type":"turn_failed","provider":"mock","sessionEnded":true,
                "error":"provider exited"}),
            )
            .await
            .unwrap();
        let mut late = mapper.map(&json!({"type":"extension_ui_request","method":"setStatus",
            "statusKey":"late","statusText":"not for an ended runtime"}));
        cell.sink.emit(late.pop().unwrap()).await.unwrap();
        manager.drain_events(&cell).await.unwrap();
        assert!(
            wire::snapshot_payload(&cell.data.lock().await.snapshot)
                .pointer(chrome)
                .is_none()
        );
        assert!(
            wire::snapshot_payload(&sibling.data.lock().await.snapshot)
                .pointer(chrome)
                .is_some()
        );
        manager.close_cell(id, &cell).await.unwrap();
        assert!(
            wire::snapshot_payload(&cell.data.lock().await.snapshot)
                .pointer(chrome)
                .is_none()
        );
        manager.close_cell(sibling_id, &sibling).await.unwrap();
    }

    #[tokio::test]
    async fn background_wait_marks_only_the_open_turn_until_it_resumes_or_ends() {
        let root = tempfile::tempdir().unwrap();
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe().unwrap(),
        );
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000097";
        let cell = staged_cell(&app, id).await;
        manager.release_event_stage(&cell).await.unwrap();
        let waiting = |turn: &str, reason: Option<&str>| json!({"type":"turn_waiting","provider":"mock","turnId":turn,"waitingFor":reason});
        let active = || async {
            wire::snapshot_payload(&cell.data.lock().await.snapshot)["activeTurn"].clone()
        };
        cell.sink
            .emit(waiting("earlier-turn", Some("background_work")))
            .await
            .unwrap();
        manager.drain_events(&cell).await.unwrap();
        assert!(
            active().await.get("waitingFor").is_none(),
            "another turn's pause"
        );
        cell.sink
            .emit(waiting("live-turn", Some("background_work")))
            .await
            .unwrap();
        manager.drain_events(&cell).await.unwrap();
        assert_eq!(active().await["waitingFor"], "background_work");
        assert_eq!(cell.data.lock().await.snapshot["status"], "running");
        cell.sink.emit(waiting("live-turn", None)).await.unwrap();
        manager.drain_events(&cell).await.unwrap();
        assert_eq!(active().await, json!({"turnId":"live-turn"}));
        cell.sink
            .emit(waiting("live-turn", Some("background_work")))
            .await
            .unwrap();
        cell.sink
            .emit(json!({"type":"turn_completed","provider":"mock","turnId":"live-turn"}))
            .await
            .unwrap();
        manager.drain_events(&cell).await.unwrap();
        assert!(active().await.is_null());
        manager.close_cell(id, &cell).await.unwrap();
    }

    #[tokio::test]
    async fn pending_stage_spills_without_overtaking_the_accepted_prompt() {
        let root = tempfile::tempdir().unwrap();
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe().unwrap(),
        );
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000002";
        let cell = staged_cell(&app, id).await;
        // A delayed acknowledgement must neither drop output nor expose it before the prompt.
        for tokens in 0..4100 {
            cell.sink
                .emit(json!({
                    "type":"usage_updated","provider":"mock","turnId":"live-turn",
                    "usage":{"outputTokens":tokens}
                }))
                .await
                .unwrap();
        }
        cell.sink
            .emit(json!({
                "type":"timeline","provider":"mock","turnId":"next-turn",
                "item":{"type":"assistant_message","text":"pending response","messageId":"pending"}
            }))
            .await
            .unwrap();
        cell.sink
            .emit(json!({
                "type":"timeline","provider":"mock","turnId":"live-turn",
                "item":{"type":"assistant_message","text":"completed response","messageId":"live"}
            }))
            .await
            .unwrap();
        cell.sink
            .emit(json!({"type":"turn_completed","provider":"mock","turnId":"live-turn"}))
            .await
            .unwrap();
        manager.drain_events(&cell).await.unwrap();
        assert_eq!(cell.data.lock().await.snapshot["lifecycle"], "running");
        assert!(cell.timeline.lock().unwrap().rows().is_empty());
        manager
            .record_submitted(
                id,
                &cell,
                &json!("steered prompt"),
                Some("client"),
                Some("live-turn"),
                false,
            )
            .await
            .unwrap();
        manager.release_event_stage(&cell).await.unwrap();
        let snapshot = cell.data.lock().await.snapshot.clone();
        assert_eq!(snapshot["lastUsage"]["outputTokens"], 4099);
        assert_eq!(snapshot["lifecycle"], "idle");
        assert_eq!(snapshot["activeTurnId"], Value::Null);
        {
            let timeline = cell.timeline.lock().unwrap();
            let rows = timeline.rows();
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0]["item"]["text"], "steered prompt");
            assert_eq!(rows[1]["item"]["messageId"], "pending");
            assert_eq!(rows[2]["item"]["messageId"], "live");
        }
        cell.cancel.cancel();
        cell.task.lock().await.take().unwrap().await.unwrap();
    }

    /// A steer the provider records once the agent reads it waits as queued, while the reply
    /// that was streaming when it was sent goes on as one message; it lands where the provider
    /// reports reading it.
    #[tokio::test]
    async fn steer_recorded_on_delivery_waits_queued_below_the_streaming_reply() {
        let root = tempfile::tempdir().unwrap();
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe().unwrap(),
        );
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000009";
        let cell = staged_cell(&app, id).await;
        let reply = |text: &str| {
            json!({"type":"timeline","provider":"mock","turnId":"live-turn",
                "item":{"type":"assistant_message","text":text,"messageId":"reply"}})
        };
        cell.sink.emit(reply("The first half, ")).await.unwrap();
        manager
            .queue_submitted(&cell, &json!("stop that"), Some("client"))
            .await
            .unwrap();
        manager.release_event_stage(&cell).await.unwrap();
        cell.sink.emit(reply("the second half.")).await.unwrap();
        manager.drain_events(&cell).await.unwrap();
        assert_eq!(
            wire::snapshot_payload(&cell.data.lock().await.snapshot)["queuedMessages"],
            json!([{"text":"stop that","clientMessageId":"client"}])
        );
        {
            let timeline = cell.timeline.lock().unwrap();
            let rows = timeline.rows();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["item"]["text"], "The first half, the second half.");
        }
        cell.sink
            .emit(
                json!({"type":"timeline","provider":"mock","turnId":"live-turn",
                "item":{"type":"user_message","text":"stop that","clientMessageId":"client",
                    "messageId":"native-1"}}),
            )
            .await
            .unwrap();
        manager.drain_events(&cell).await.unwrap();
        assert!(
            cell.data
                .lock()
                .await
                .snapshot
                .get("queuedMessages")
                .is_none()
        );
        {
            let timeline = cell.timeline.lock().unwrap();
            let rows = timeline.rows();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[1]["item"]["type"], "user_message");
            assert_eq!(rows[1]["item"]["clientMessageId"], "client");
        }
        // A message the run ends without reading does not stay queued.
        manager
            .queue_submitted(&cell, &json!("and this"), Some("other"))
            .await
            .unwrap();
        assert!(
            cell.data
                .lock()
                .await
                .snapshot
                .get("queuedMessages")
                .is_some()
        );
        cell.sink
            .emit(json!({"type":"turn_completed","provider":"mock","turnId":"live-turn"}))
            .await
            .unwrap();
        manager.drain_events(&cell).await.unwrap();
        assert!(
            cell.data
                .lock()
                .await
                .snapshot
                .get("queuedMessages")
                .is_none()
        );
        cell.cancel.cancel();
        cell.task.lock().await.take().unwrap().await.unwrap();
    }

    #[tokio::test]
    async fn omp_restart_replacement_drops_unread_steers_from_the_previous_owner() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000081";
        let cell = staged_cell(&app, id).await;
        manager.release_event_stage(&cell).await?;
        manager
            .queue_submitted(&cell, &json!("revise"), Some("steer"))
            .await?;
        // Reload samples the live snapshot before closing its owner.
        let sampled = manager.agent_snapshot(id).await?.unwrap();
        assert_eq!(
            snapshot_payload(&sampled)["queuedMessages"][0]["clientMessageId"],
            "steer"
        );
        manager.close_cell(id, &cell).await?;
        let (next, _receiver) = manager.make_cell(id, sampled, false).await?;
        let payload = snapshot_payload(&next.data.lock().await.snapshot);
        assert!(payload.get("queuedMessages").is_none());
        assert!(payload["activeTurn"].is_null());
        Ok(())
    }

    #[tokio::test]
    async fn pending_stage_failure_ends_running_state_and_allows_close() {
        let root = tempfile::tempdir().unwrap();
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe().unwrap(),
        );
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000003";
        let cell = staged_cell(&app, id).await;
        cell.sink.emit(json!({})).await.unwrap();
        assert!(manager.release_event_stage(&cell).await.is_err());
        cell.task.lock().await.take().unwrap().await.unwrap();
        let snapshot = cell.data.lock().await.snapshot.clone();
        assert_eq!(snapshot["lifecycle"], "error");
        assert_eq!(snapshot["lastTurnOutcome"], "turn_failed");
        assert_eq!(snapshot["activeTurnId"], Value::Null);
        assert_eq!(snapshot["_live"], false);
        assert!(cell.data.lock().await.session.is_none());
        assert!(cell.owner_ended.is_cancelled());
        assert!(cell.barriers.lock().await.is_empty());
        assert!(
            manager
                .update_snapshot(&cell, |snapshot| {
                    snapshot["lifecycle"] = json!("running");
                    snapshot["activeTurnId"] = json!("late-acceptance");
                    Ok(())
                })
                .await
                .is_err()
        );
        assert_eq!(cell.data.lock().await.snapshot["lifecycle"], "error");
        assert_eq!(cell.data.lock().await.snapshot["activeTurnId"], Value::Null);
        manager.close_cell(id, &cell).await.unwrap();
        assert!(manager.cell(id).await.is_err());
    }

    #[tokio::test]
    async fn idle_provider_exit_on_shutdown_does_not_invent_or_replace_a_turn() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let blank = staged_cell(&app, "blank").await;
        let done = staged_cell(&app, "done").await;
        for cell in [&blank, &done] {
            manager.release_event_stage(cell).await?;
        }
        {
            let mut data = blank.data.lock().await;
            for key in ["activeTurn", "activeTurnId", "activeForegroundTurnId"] {
                data.snapshot[key] = Value::Null;
            }
            data.snapshot["status"] = json!("idle");
            data.snapshot["lifecycle"] = json!("idle");
        }
        manager
            .apply_event(
                "done",
                &done,
                json!({"type":"turn_completed","provider":"mock","turnId":"live-turn"}),
                false,
            )
            .await?;
        app.cancel.cancel();
        for (id, cell, outcome) in [
            ("blank", &blank, Value::Null),
            ("done", &done, json!("turn_completed")),
        ] {
            manager.apply_event(id, cell, json!({"type":"turn_failed","sessionEnded":true,"provider":"mock","error":"process ended"}), false).await?;
            let data = cell.data.lock().await;
            assert!(data.owner_ended && data.session.is_none());
            assert_eq!(data.snapshot["lastTurnOutcome"], outcome);
            assert_eq!(data.snapshot["status"], "idle");
        }
        Ok(())
    }

    #[tokio::test]
    async fn provider_exit_during_daemon_shutdown_is_not_a_system_error() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let app = AppState::new(
            home.clone(),
            root.path().into(),
            std::env::current_exe().unwrap(),
        );
        let manager = &app.agents;
        manager
            .storage
            .get_or_init(|| async { AgentStorage::new(home.clone()) })
            .await;
        let id = "00000000-0000-4000-8000-000000000014";
        let cell = staged_cell(&app, id).await;
        {
            let mut data = cell.data.lock().await;
            data.snapshot["internal"] = json!(false);
            data.snapshot["cwd"] = json!(root.path());
            data.snapshot["createdAt"] = json!(now());
        }
        cell.sink
            .emit(json!({
                "type":"timeline","provider":"mock","turnId":"live-turn",
                "item":{"type":"assistant_message","text":"last output","messageId":"last"}
            }))
            .await
            .unwrap();
        // Shutdown cancels every provider first, so their exits arrive afterwards.
        app.cancel.cancel();
        cell.sink
            .emit(json!({
                "type":"turn_failed","provider":"mock","turnId":"live-turn",
                "sessionEnded":true,"error":"JSONL process exited: Ok(0)"
            }))
            .await
            .unwrap();
        manager.drain_events(&cell).await.unwrap();
        manager.release_event_stage(&cell).await.unwrap();
        let snapshot = manager.agent_snapshot(id).await.unwrap().unwrap();
        assert!(snapshot["lastError"].is_null(), "{}", snapshot["lastError"]);
        let rows = cell.timeline.lock().unwrap().rows();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["item"]["text"], "last output");
    }

    #[tokio::test]
    async fn provider_exit_clears_ownership_preserves_fifo_and_rejects_late_ack() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let app = AppState::new(
            home.clone(),
            root.path().into(),
            std::env::current_exe().unwrap(),
        );
        let manager = &app.agents;
        manager
            .storage
            .get_or_init(|| async { AgentStorage::new(home.clone()) })
            .await;
        let id = "00000000-0000-4000-8000-000000000004";
        let cell = staged_cell(&app, id).await;
        {
            let mut data = cell.data.lock().await;
            data.snapshot["internal"] = json!(false);
            data.snapshot["cwd"] = json!(root.path());
            data.snapshot["createdAt"] = json!(now());
            data.snapshot["pendingPermissions"] = json!([{"id":"permission"}]);
            data.snapshot["liveProviderTasks"] = json!([{"token":"expired","background":true}]);
            data.pending_replacement = true;
        }
        cell.sink
            .emit(json!({
                "type":"timeline","provider":"mock","turnId":"live-turn",
                "item":{"type":"assistant_message","text":"last output","messageId":"last"}
            }))
            .await
            .unwrap();
        cell.sink
            .emit(json!({
                "type":"turn_failed","provider":"mock","turnId":"live-turn",
                "sessionEnded":true,"error":"Provider process exited"
            }))
            .await
            .unwrap();
        manager.drain_events(&cell).await.unwrap();
        assert!(manager.session(id).await.unwrap().is_some());
        manager
            .record_submitted(
                id,
                &cell,
                &json!("submitted prompt"),
                Some("client"),
                Some("live-turn"),
                false,
            )
            .await
            .unwrap();
        manager.release_event_stage(&cell).await.unwrap();
        let snapshot = manager.agent_snapshot(id).await.unwrap().unwrap();
        assert_eq!(snapshot["lifecycle"], "error");
        assert_eq!(snapshot["lastTurnOutcome"], "turn_failed");
        assert_eq!(snapshot["_live"], false);
        assert!(snapshot["activeTurn"].is_null());
        assert!(snapshot["activeTurnId"].is_null());
        assert!(snapshot["activeForegroundTurnId"].is_null());
        assert_eq!(snapshot["pendingPermissions"], json!([]));
        assert!(snapshot.get("liveProviderTasks").is_none());
        assert!(manager.session(id).await.unwrap().is_none());
        assert!(!manager.has_in_flight_run(id).await.unwrap());
        assert!(cell.owner_ended.is_cancelled());
        assert!(!cell.data.lock().await.pending_replacement);
        assert!(cell.barriers.lock().await.is_empty());
        {
            let timeline = cell.timeline.lock().unwrap();
            let rows = timeline.rows();
            assert_eq!(rows[0]["item"]["text"], "submitted prompt");
            assert_eq!(rows[1]["item"]["text"], "last output");
            assert_eq!(
                rows[2]["item"]["text"],
                "[System Error] Provider process exited"
            );
        }
        assert!(
            manager
                .update_snapshot(&cell, |snapshot| {
                    snapshot["lifecycle"] = json!("running");
                    snapshot["activeTurnId"] = json!("late-ack");
                    Ok(())
                })
                .await
                .is_err()
        );
        cell.sink
            .emit(json!({"type":"turn_completed","provider":"mock","turnId":"live-turn"}))
            .await
            .unwrap();
        cell.sink
            .emit(json!({"type":"turn_started","provider":"mock","turnId":"late-start"}))
            .await
            .unwrap();
        manager.drain_events(&cell).await.unwrap();
        let stored = AgentStorage::new(home).get(id).await.unwrap().unwrap();
        assert_eq!(stored["lastStatus"], "error");
        assert_eq!(stored["lastTurnOutcome"], "turn_failed");
        assert_eq!(
            manager.agent_snapshot(id).await.unwrap().unwrap()["lifecycle"],
            "error"
        );
        manager.close_cell(id, &cell).await.unwrap();
        assert!(manager.cell(id).await.is_err());
    }

    #[tokio::test]
    async fn unexpected_event_consumer_end_settles_active_owner() {
        let root = tempfile::tempdir().unwrap();
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe().unwrap(),
        );
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000005";
        let cell = staged_cell(&app, id).await;
        manager.release_event_stage(&cell).await.unwrap();
        cell.cancel.cancel();
        cell.task.lock().await.take().unwrap().await.unwrap();
        let snapshot = manager.agent_snapshot(id).await.unwrap().unwrap();
        assert_eq!(snapshot["lifecycle"], "error");
        assert_eq!(snapshot["_live"], false);
        assert!(snapshot["activeTurnId"].is_null());
        assert!(manager.session(id).await.unwrap().is_none());
        assert!(cell.owner_ended.is_cancelled());
        manager.close_cell(id, &cell).await.unwrap();
    }

    #[tokio::test]
    async fn close_without_terminal_event_records_cancellation() {
        let root = tempfile::tempdir().unwrap();
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe().unwrap(),
        );
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000006";
        let cell = staged_cell(&app, id).await;
        manager.release_event_stage(&cell).await.unwrap();
        manager.close_cell(id, &cell).await.unwrap();
        let data = cell.data.lock().await;
        assert_eq!(data.snapshot["lifecycle"], "closed");
        assert_eq!(data.snapshot["lastTurnOutcome"], "turn_canceled");
        assert_eq!(data.snapshot["_live"], false);
        assert!(data.snapshot["activeTurnId"].is_null());
        assert!(data.session.is_none());
        assert!(cell.owner_ended.is_cancelled());
    }

    async fn timeline_request(manager: &AgentManager, id: &str, options: Value) -> Value {
        let (source, mut output) = RequestContext::attach(crate::transport::SourceConfig {
            id: "history-test-source".into(),
            session_id: "history-test-session".into(),
            client_id: "history-test-client".into(),
            capabilities: json!({"owned_subscriptions":true,"all_providers":true,"timeline_notifications":true}),
            principal: json!({"id":"owner","kind":"owner"}),
            permissions: Arc::new(std::sync::RwLock::new(
                ["workspace.read".to_owned()].into_iter().collect(),
            )),
            routed: false,
            app_version: None,
            cancel: CancellationToken::new(),
        });
        let mut message = json!({
            "type":"fetch_agent_timeline_request","requestId":"history",
            "agentId":id,"projection":"projected"
        });
        merge(&mut message, &options);
        let request = source.for_request(message.clone());
        assert!(manager.handle(&request, &message).await.unwrap());
        let frame = output.recv().await.unwrap();
        let OutboundFrame::Text(text) = &frame.frame else {
            panic!("expected timeline response");
        };
        let response: Value = serde_json::from_str(text).unwrap();
        assert_eq!(response["message"]["type"], "fetch_agent_timeline_response");
        let payload = response["message"]["payload"].clone();
        assert!(payload["error"].is_null(), "{payload}");
        source.detach();
        payload
    }

    /// Read a private native journal with the real parser, without launching a CLI.
    async fn omp_history_session(
        app: &AppState,
        id: &str,
        cell: &AgentCell,
    ) -> Result<Arc<dyn AgentSession>> {
        let provider = JsonlProvider::new(ProviderSpec {
            id: "omp".into(),
            family: "omp".into(),
            command: Vec::new(),
            env: BTreeMap::new(),
            options: json!({}),
            defaults: json!({}),
            runtime_settings: json!({}),
            configured_models: Vec::new(),
        });
        let persistence = cell.data.lock().await.snapshot["persistence"].clone();
        provider
            .resume_session(
                persistence,
                json!({}),
                LaunchContext {
                    agent_id: id.into(),
                    home: app.home.clone(),
                    executable: app.executable.clone(),
                    env: BTreeMap::new(),
                    mcp_servers: json!({}),
                    tool_catalog: json!([]),
                    tool_manifest: json!([]),
                    tool_executor: None,
                    cancel: cell.cancel.child_token(),
                },
                json!({"purpose":"history"}),
                cell.sink.clone(),
            )
            .await
    }

    #[tokio::test]
    async fn omp_restart_replays_interrupted_turn_without_resending_unread_steer() -> Result<()> {
        use crate::agent::receipts::{Admission, Settlement};
        use crate::providers::pi_omp::Mapper;

        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let transcript = root.path().join("native.jsonl");
        let id = "00000000-0000-4000-8000-000000000082";
        let stamp = "2026-10-24T00:00:00.000Z";
        let question = json!({"role":"user","timestamp":1720000000001_u64,"content":"continue"});
        let reply = json!({"role":"assistant","responseId":"native-answer","content":[
            {"type":"thinking","thinking":"checking"},{"type":"text","text":"first part"}
        ]});
        let steer = json!({"role":"user","timestamp":1720000000002_u64,"steering":true,"content":"continue"});
        let lines = [
            json!({"type":"session","version":3,"id":"native","cwd":root.path(),"timestamp":stamp}),
            json!({"type":"message","id":"q","parentId":null,"timestamp":stamp,"message":question}),
            json!({"type":"message","id":"a","parentId":"q","timestamp":stamp,"message":reply}),
            json!({"type":"message","id":"s","parentId":"a","timestamp":stamp,"message":steer}),
            json!({"type":"message","id":"tail","parentId":"s","timestamp":stamp,"message":{
                "role":"assistant","content":[{"type":"text","text":"saved before disconnect"}]
            }}),
        ];
        let journal = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        tokio::fs::write(&transcript, journal).await?;
        let persistence = json!({"provider":"omp","sessionId":"native","nativeHandle":transcript,
            "metadata":{"cwd":root.path(),"model":"test/model"}});
        let request = json!({"prompt":"continue","activeTurnBehavior":"steer"});
        let accepted = {
            let app = AppState::new(home.clone(), root.path().into(), std::env::current_exe()?);
            let manager = &app.agents;
            let store = manager
                .storage
                .get_or_init(|| async { AgentStorage::new(home.clone()) })
                .await;
            let snapshot = json!({
                "id":id,"provider":"omp","cwd":root.path(),"config":{},"persistence":persistence,
                "createdAt":stamp,"updatedAt":stamp,"requiresAttention":false
            });
            let (cell, _receiver) = manager.make_cell(id, snapshot, true).await?;
            cell.data.lock().await.ready = true;
            let mut mapper = Mapper::new("omp", "omp");
            mapper.begin_turn("turn");
            manager
                .apply_event(id, &cell, mapper.announce_turn(), false)
                .await?;
            manager
                .record_submitted(
                    id,
                    &cell,
                    &request["prompt"],
                    Some("first"),
                    Some("turn"),
                    false,
                )
                .await?;
            mapper.queue_client_message("continue", Some("first"));
            mapper.queue_client_message("continue", Some("read"));
            for frame in [
                json!({"type":"message_end","message":question}),
                json!({"type":"message_start","messageId":"rpc","message":{"role":"assistant","content":[]}}),
                json!({"type":"message_end","messageId":"rpc","message":reply}),
                json!({"type":"message_end","message":steer}),
            ] {
                for event in mapper.map(&frame) {
                    manager.apply_event(id, &cell, event, false).await?;
                }
            }
            let receipts = MessageReceipts::new(home.clone());
            let Admission::Run(_owner) = receipts.admit(id, "unread", &request).await? else {
                panic!("expected a new steer");
            };
            assert!(receipts.begin_dispatch(id, "unread").await?);
            manager
                .queue_submitted(&cell, &request["prompt"], Some("unread"))
                .await?;
            let accepted = receipts
                .settle(
                    id,
                    "unread",
                    Settlement::Accepted {
                        result: Some(json!({"disposition":"steered"})),
                        correlation: json!({"turnId":"turn","delivery":"steer"}),
                    },
                )
                .await?;
            store.flush(id).await?;
            assert_eq!(store.get(id).await?.unwrap()["lastStatus"], "running");
            // Drop the owner without a terminal frame or orderly manager shutdown.
            accepted
        };

        let app = AppState::new(home.clone(), root.path().into(), std::env::current_exe()?);
        let manager = &app.agents;
        manager
            .storage
            .get_or_init(|| async { AgentStorage::new(home.clone()) })
            .await;
        manager
            .receipts
            .get_or_init(|| async { MessageReceipts::new(home) })
            .await;
        manager.restore_persisted_state().await?;
        let closed = manager.agent_snapshot(id).await?.unwrap();
        assert_eq!(closed["status"], "closed");
        assert_eq!(closed["lastTurnOutcome"], "turn_canceled");
        assert!(closed["activeTurn"].is_null());
        assert!(closed.get("queuedMessages").is_none());
        let mut retry = request;
        retry["messageId"] = json!("unread");
        let duplicate = manager.send(&json!({"kind":"owner"}), id, retry).await?;
        assert_eq!(duplicate["deduplicated"], true);
        assert_eq!(duplicate["receipt"], accepted);
        assert!(manager.agents.read().await.is_empty());

        let (cell, receiver) = manager.make_cell(id, closed, false).await?;
        *cell.task.lock().await = Some(manager.start_events(id, &cell, receiver));
        let session = omp_history_session(&app, id, &cell).await?;
        manager
            .register_session(id, &cell, session, Some(persistence), true)
            .await?;
        manager.hydrate_history(id, &cell, false).await?;
        let resumed = manager.agent_snapshot(id).await?.unwrap();
        assert_eq!(resumed["historySync"]["status"], "complete");
        assert_eq!(resumed["status"], "idle");
        assert!(resumed.get("queuedMessages").is_none());
        let rows = Timeline::load(&manager.timeline_path(id)?, id)?.all_rows()?;
        assert_eq!(rows.len(), 5);
        for (index, client) in [(0, "first"), (3, "read")] {
            assert_eq!(rows[index]["item"]["clientMessageId"], client);
            assert_eq!(rows[index]["item"]["messageId"], client);
            assert_eq!(rows[index]["turnId"], "turn");
        }
        assert_ne!(rows[0]["providerMessageId"], rows[3]["providerMessageId"]);
        let marker = &rows[1]["item"]["metadata"]["ompStreamMessageId"];
        assert!(marker.is_string());
        assert_eq!(marker, &rows[2]["item"]["messageId"]);
        assert_eq!(rows[4]["item"]["text"], "saved before disconnect");
        assert_eq!(manager.receipts()?.get(id, "unread").await?, accepted);
        manager.close_cell(id, &cell).await?;
        Ok(())
    }

    #[tokio::test]
    async fn omp_history_recovers_partial_checkpoint_before_public_timeline_and_live_events() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("psess");
        let original = root.path().join("original.jsonl");
        let records = [
            json!({"type":"title","title":"History fixture","v":1,"updatedAt":"2026-10-24T00:00:00.000Z","pad":""}),
            json!({"type":"session","version":3,"id":"native-session","cwd":root.path(),"timestamp":"2026-10-24T00:00:00.000Z"}),
            json!({"type":"model_change","id":"model","parentId":null,"model":"test/model"}),
            json!({"type":"message","id":"user-old","parentId":"model","timestamp":"2026-10-24T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"old question"}]}}),
            json!({"type":"message","id":"abandoned","parentId":"user-old","message":{"role":"assistant","content":[{"type":"text","text":"inactive branch"}]}}),
            json!({"type":"message","id":"answer-old","parentId":"user-old","timestamp":"2026-10-24T00:00:02.000Z","message":{"role":"assistant","responseId":"answer-old","content":[{"type":"text","text":"old answer"}]}}),
            json!({"type":"message","id":"user-recent","parentId":"answer-old","timestamp":"2026-10-31T00:00:01.000Z","message":{"role":"user","content":"recent question"}}),
            json!({"type":"message","id":"answer-recent","parentId":"user-recent","timestamp":"2026-10-31T00:00:02.000Z","message":{"role":"assistant","responseId":"answer-recent","content":[{"type":"text","text":"recent answer"}]}}),
        ];
        let original_bytes = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        tokio::fs::write(&original, &original_bytes).await.unwrap();
        let app = AppState::new(
            home.clone(),
            root.path().to_owned(),
            std::env::current_exe().unwrap(),
        );
        let manager = &app.agents;
        manager
            .storage
            .get_or_init(|| async { AgentStorage::new(home.clone()) })
            .await;
        let id = "00000000-0000-4000-8000-000000000001";
        let mut partial = Timeline::new();
        partial.append(
            json!({"type":"notification","level":"info","message":"previous startup"}),
            &json!({}),
        );
        partial.append(
            json!({"type":"user_message","text":"recent question","messageId":"user-recent"}),
            &json!({}),
        );
        partial
            .persist(&manager.timeline_path(id).unwrap(), id)
            .unwrap();
        let old_epoch = partial.epoch().to_owned();
        let persistence = json!({
            "provider":"omp","sessionId":"native-session","nativeHandle":original,
            "metadata":{"cwd":root.path(),"model":"test/model"}
        });
        let snapshot = json!({
            "id":id,"provider":"omp","cwd":root.path(),"config":{"model":"test/model"},
            "persistence":persistence,"internal":false,"createdAt":"2026-10-24T00:00:00.000Z",
            "updatedAt":"2026-10-31T00:00:02.000Z","requiresAttention":false
        });
        let (cell, receiver) = manager.make_cell(id, snapshot, false).await.unwrap();
        assert!(!cell.data.lock().await.history_primed);
        *cell.task.lock().await = Some(manager.start_events(id, &cell, receiver));
        let session = omp_history_session(&app, id, &cell).await.unwrap();
        {
            let mut data = cell.data.lock().await;
            data.session = Some(session.clone());
            data.ready = true;
            data.snapshot["lifecycle"] = json!("idle");
        }
        // Reproduce a fetch racing the owning resume, plus startup/live output
        // arriving before that resume finishes its history read.
        let lane = manager.lane(id).await;
        let lane_guard = lane.lock().await;
        let pending = timeline_request(manager, id, json!({"direction":"tail","limit":2}));
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        for item in [
            json!({"type":"notification","level":"info","message":"current startup"}),
            json!({"type":"user_message","text":"live question","messageId":"user-live"}),
        ] {
            cell.sink
                .emit(json!({"type":"timeline","provider":"omp","item":item}))
                .await
                .unwrap();
        }
        manager.drain_events(&cell).await.unwrap();
        let hydration = manager.hydrate_history(id, &cell, false);
        tokio::pin!(hydration);
        assert!(futures_util::poll!(&mut hydration).is_pending());
        cell.sink
            .emit(json!({"type":"timeline","provider":"omp","item":{
                "type":"assistant_message","text":"live answer","messageId":"answer-live"
            }}))
            .await
            .unwrap();
        hydration.await.unwrap();
        drop(lane_guard);
        let tail = pending.await;
        assert_ne!(tail["epoch"], old_epoch);
        assert_eq!(tail["hasOlder"], true);
        assert_eq!(tail["entries"][0]["item"]["messageId"], "user-live");
        assert_eq!(tail["entries"][1]["item"]["messageId"], "answer-live");

        let stale = timeline_request(
            manager,
            id,
            json!({
                "direction":"after","limit":2,"cursor":{"epoch":old_epoch,"seq":2}
            }),
        )
        .await;
        assert_eq!(stale["reset"], true);
        assert_eq!(stale["entries"], tail["entries"]);
        let before = timeline_request(
            manager,
            id,
            json!({
                "direction":"before","limit":2,"cursor":tail["startCursor"]
            }),
        )
        .await;
        assert_eq!(before["entries"][0]["item"]["messageId"], "answer-recent");
        assert_eq!(before["entries"][1]["item"]["type"], "notification");

        let mut cursor = json!({"epoch":tail["epoch"],"seq":0});
        let mut entries = Vec::new();
        loop {
            let page = timeline_request(
                manager,
                id,
                json!({
                    "direction":"after","limit":2,"cursor":cursor
                }),
            )
            .await;
            entries.extend(page["entries"].as_array().unwrap().iter().cloned());
            if page["hasNewer"] != true {
                break;
            }
            let next = page["endCursor"].clone();
            assert_ne!(next, cursor);
            cursor = next;
        }
        assert_eq!(
            entries
                .iter()
                .filter(|row| row["item"]["type"] == "notification"
                    && row["item"]["message"] == "previous startup")
                .count(),
            1
        );
        assert_eq!(entries[0]["item"]["messageId"], "user-old");
        assert_eq!(entries[0]["timestamp"], "2026-10-24T00:00:01.000Z");
        assert_eq!(entries[1]["item"]["messageId"], "answer-old");
        let message_ids: Vec<_> = entries
            .iter()
            .filter_map(|row| row["item"]["messageId"].as_str())
            .collect();
        assert_eq!(
            message_ids,
            [
                "user-old",
                "answer-old",
                "user-recent",
                "answer-recent",
                "user-live",
                "answer-live"
            ]
        );
        assert!(
            entries
                .windows(2)
                .all(|rows| rows[0]["seqEnd"].as_i64() < rows[1]["seqStart"].as_i64())
        );
        manager.hydrate_history(id, &cell, false).await.unwrap();
        let unchanged = timeline_request(manager, id, json!({"direction":"tail","limit":2})).await;
        assert_eq!(unchanged["epoch"], tail["epoch"]);
        assert_eq!(unchanged["window"], tail["window"]);
        let recovered = Timeline::load(&manager.timeline_path(id).unwrap(), id).unwrap();
        assert_eq!(
            recovered.items(),
            entries
                .iter()
                .map(|row| row["item"].clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(recovered.epoch(), tail["epoch"].as_str().unwrap());
        assert_eq!(
            recovered.fetch(&json!({"limit":0}))["window"],
            tail["window"]
        );
        assert_eq!(
            tokio::fs::read(&original).await.unwrap(),
            original_bytes.as_bytes()
        );
        session.close().await.unwrap();
        cell.cancel.cancel();
        cell.task.lock().await.take().unwrap().await.unwrap();
    }

    #[tokio::test]
    async fn archived_history_reopen_refresh_and_close_preserve_activity_stamps() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let transcript = root.path().join("history.jsonl");
        let lines = [
            json!({"type":"session","version":3,"id":"native-history","cwd":root.path(),"timestamp":"2026-01-01T00:00:00.000Z"}),
            json!({"type":"message","id":"question","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"old question"}}),
            json!({"type":"message","id":"answer","parentId":"question","timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"old answer"}]}}),
        ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
        tokio::fs::write(&transcript, &lines).await.unwrap();
        let app = AppState::new(
            home.clone(),
            root.path().into(),
            std::env::current_exe().unwrap(),
        );
        let manager = &app.agents;
        manager
            .storage
            .get_or_init(|| async { AgentStorage::new(home.clone()) })
            .await;
        let id = "00000000-0000-4000-8000-000000000044";
        let persistence = json!({"provider":"omp","sessionId":"native-history","nativeHandle":transcript,"metadata":{"cwd":root.path()}});
        let original = json!({
            "id":id,"provider":"omp","cwd":root.path(),"config":{},"internal":false,
            "persistence":persistence,"lastStatus":"closed","requiresAttention":false,
            "createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-03T00:00:00.000Z",
            "lastActivityAt":"2026-01-01T00:00:02.000Z","archivedAt":"2026-01-03T00:00:00.000Z",
            "_historyOnly":true
        });
        manager
            .storage()
            .unwrap()
            .upsert(original.clone())
            .await
            .unwrap();
        let (cell, receiver) = manager
            .make_cell(id, original.clone(), false)
            .await
            .unwrap();
        *cell.task.lock().await = Some(manager.start_events(id, &cell, receiver));
        let session = omp_history_session(&app, id, &cell).await.unwrap();
        let restored = manager
            .register_session(id, &cell, session, Some(persistence.clone()), true)
            .await
            .unwrap();
        assert_eq!(restored["updatedAt"], original["updatedAt"]);
        assert_eq!(restored["lastActivityAt"], original["lastActivityAt"]);
        manager.hydrate_history(id, &cell, true).await.unwrap();
        assert_eq!(
            cell.timeline.lock().unwrap().rows()[1]["item"]["text"],
            "old answer"
        );
        let refreshed = manager.agent_snapshot(id).await.unwrap().unwrap();
        assert_eq!(refreshed["updatedAt"], original["updatedAt"]);
        assert_eq!(refreshed["lastActivityAt"], original["lastActivityAt"]);
        assert_eq!(refreshed["historySync"]["status"], "complete");
        manager.close_cell(id, &cell).await.unwrap();
        let closed = AgentStorage::new(home.clone())
            .get(id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(closed["updatedAt"], original["updatedAt"]);
        assert_eq!(closed["lastActivityAt"], original["lastActivityAt"]);
        assert_eq!(closed["archivedAt"], original["archivedAt"]);
        assert_eq!(tokio::fs::read_to_string(&transcript).await.unwrap(), lines);
        #[cfg(unix)]
        for changed in [false, true] {
            if changed {
                let question = json!({"type":"message","id":"question-2","parentId":"answer",
                    "timestamp":"2026-01-02T00:00:01.000Z","message":{"role":"user","content":"new question"}});
                let answer = json!({"type":"message","id":"answer-2","parentId":"question-2",
                    "timestamp":"2026-01-02T00:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"new answer"}]}});
                tokio::fs::write(&transcript, format!("{lines}\n{question}\n{answer}\n"))
                    .await
                    .unwrap();
            }
            let checkpoint = Timeline::load(&manager.timeline_path(id).unwrap(), id).unwrap();
            assert!(checkpoint.native_revision().is_some());
            let epoch = checkpoint.epoch().to_owned();
            drop(checkpoint);
            let (cell, receiver) = manager
                .make_cell(id, original.clone(), false)
                .await
                .unwrap();
            *cell.task.lock().await = Some(manager.start_events(id, &cell, receiver));
            let session = omp_history_session(&app, id, &cell).await.unwrap();
            manager
                .register_session(id, &cell, session, Some(persistence.clone()), true)
                .await
                .unwrap();
            manager.hydrate_history(id, &cell, false).await.unwrap();
            {
                let timeline = cell.timeline.lock().unwrap();
                assert_eq!(
                    timeline.epoch() == epoch,
                    !changed,
                    "only a changed native marker replays"
                );
                assert_eq!(timeline.rows().len(), if changed { 4 } else { 2 });
            }
            assert!(cell.data.lock().await.history_primed);
            manager.close_cell(id, &cell).await.unwrap();
        }
    }

    #[test]
    fn turn_failure_message_includes_code_and_distinct_diagnostic() {
        assert_eq!(
            turn_failed_message(&json!({"error":"  boom  ","code":" E42 ","diagnostic":"boom"})),
            "boom\n\ncode: E42"
        );
        assert_eq!(
            turn_failed_message(&json!({"error":"","diagnostic":"stderr tail"})),
            "Provider run failed\n\nstderr tail"
        );
    }

    #[test]
    fn canceled_work_is_not_ready_for_review_but_its_retry_can_be() {
        let mut worker =
            json!({"lifecycle":"idle","lastTurnOutcome":"turn_canceled","requiresAttention":false});
        assert_eq!(transition_attention(Some("running"), &mut worker), None);
        assert_eq!(worker["requiresAttention"], false);

        worker["lastTurnOutcome"] = json!("turn_completed");
        assert_eq!(
            transition_attention(Some("running"), &mut worker),
            Some("finished")
        );
        let notification = worker["attention"].clone();
        worker["lastTurnOutcome"] = json!("turn_canceled");
        assert_eq!(transition_attention(Some("running"), &mut worker), None);
        assert_eq!(worker["attention"], notification);
    }

    #[test]
    fn attention_is_edge_triggered_and_keeps_unread_state() {
        let mut finished = json!({"lifecycle":"idle","requiresAttention":false});
        assert_eq!(
            transition_attention(Some("running"), &mut finished),
            Some("finished")
        );
        assert_eq!(finished["attention"]["attentionReason"], "finished");

        // An unread finish is not replaced by a later failure.
        let mut failed = finished.clone();
        failed["lifecycle"] = json!("error");
        assert_eq!(transition_attention(Some("running"), &mut failed), None);
        assert_eq!(failed["attentionReason"], "finished");

        let mut errored = json!({"lifecycle":"error","requiresAttention":false});
        assert_eq!(
            transition_attention(Some("running"), &mut errored),
            Some("error")
        );
        let mut still_error = json!({"lifecycle":"error","requiresAttention":false});
        assert_eq!(transition_attention(Some("error"), &mut still_error), None);

        let mut started = json!({"lifecycle":"running","requiresAttention":false});
        assert_eq!(transition_attention(Some("idle"), &mut started), None);

        let mut internal = json!({"lifecycle":"idle","internal":true});
        assert_eq!(transition_attention(Some("running"), &mut internal), None);
    }
}

#[cfg(test)]
#[path = "runtime_reconcile_tests.rs"]
mod reconcile_tests;
