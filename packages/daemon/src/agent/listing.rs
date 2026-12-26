use super::*;

/// Reuse the request's buffer for ASCII without losing context-sensitive Unicode casing.
pub(super) fn lowercase_for_search<'a>(value: &str, buffer: &'a mut String) -> &'a str {
    if value.is_ascii() {
        value.clone_into(buffer);
        buffer.make_ascii_lowercase();
    } else {
        *buffer = value.to_lowercase();
    }
    buffer
}

fn timestamp(value: &Value) -> i64 {
    value
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.timestamp_millis())
        .unwrap_or(0)
}
fn activity_time(value: &Value) -> i64 {
    [
        "updatedAt",
        "lastUserMessageAt",
        "attentionTimestamp",
        "archivedAt",
        "createdAt",
    ]
    .iter()
    .map(|key| timestamp(&value[*key]))
    .max()
    .unwrap_or(0)
}
fn status_order(value: &Value) -> u8 {
    match text(value, "status") {
        Some("running") => 0,
        Some("initializing") => 1,
        Some("idle") => 2,
        Some("error") => 3,
        Some("closed") => 4,
        _ => 255,
    }
}
fn list_item(mut snapshot: Value) -> Value {
    let mut item = json!({"shortId":text(&snapshot,"id").unwrap_or("").chars().take(7).collect::<String>(),"model":snapshot["runtimeInfo"].get("model").filter(|v|!v.is_null()).unwrap_or(&snapshot["model"]),"archivedAt":snapshot["archivedAt"],"requiresAttention":snapshot["requiresAttention"]==true,"attentionReason":snapshot["attentionReason"],"attentionTimestamp":snapshot["attentionTimestamp"]});
    for key in [
        "id",
        "title",
        "provider",
        "thinkingOptionId",
        "effectiveThinkingOptionId",
        "status",
        "cwd",
        "createdAt",
        "updatedAt",
        "lastUserMessageAt",
        "labels",
    ] {
        item[key] = snapshot
            .get_mut(key)
            .map(Value::take)
            .unwrap_or(Value::Null);
    }
    if snapshot["providerUnavailable"] == true {
        item["providerUnavailable"] = json!(true);
    }
    item
}
pub fn select_agent_list_items(agents: Vec<Value>, options: &Value) -> Result<Vec<Value>> {
    let since = chrono::Utc::now().timestamp_millis()
        - (options["sinceHours"].as_f64().unwrap_or(48.0) * 3_600_000.0) as i64;
    let statuses = options["statuses"].as_array().filter(|v| !v.is_empty());
    let cwd = text(options, "cwd").map(Path::new);
    let mut items = agents
        .into_iter()
        .enumerate()
        .filter(|(_, agent)| {
            cwd.is_none_or(|root| {
                text(agent, "cwd").is_some_and(|path| Path::new(path).starts_with(root))
            })
        })
        .filter_map(|(index, agent)| {
            let snapshot = if agent.get("config").is_some() {
                snapshot_payload(&agent)
            } else {
                agent
            };
            if statuses.is_some_and(|s| !s.contains(&snapshot["status"])) {
                return None;
            }
            let time = activity_time(&snapshot);
            if snapshot["archivedAt"].is_string() && time < since {
                return None;
            }
            // The source ordinal preserves stable ties even at the page boundary.
            let key = (
                std::cmp::Reverse(snapshot["requiresAttention"] == true),
                status_order(&snapshot),
                std::cmp::Reverse(time),
                index,
            );
            Some((key, snapshot))
        })
        .collect::<Vec<_>>();
    let limit = options["limit"].as_i64().unwrap_or(50);
    let length = if limit < 0 {
        items.len().saturating_sub(limit.unsigned_abs() as usize)
    } else {
        limit as usize
    };
    if length < items.len() {
        items.select_nth_unstable_by_key(length, |(key, _)| *key);
        items.truncate(length);
    }
    items.sort_unstable_by_key(|(key, _)| *key);
    Ok(items
        .into_iter()
        .map(|(_, snapshot)| list_item(snapshot))
        .collect())
}
impl AgentManager {
    pub async fn list_agents(&self, actor: &Value, mut options: Value) -> Result<Vec<Value>> {
        let requested = text(&options, "cwd")
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(str::to_owned);
        if let Some(cwd) = requested {
            let home = self.app()?.user_home.clone();
            let expanded = if cwd == "~" {
                home
            } else if let Some(suffix) = cwd.strip_prefix("~/") {
                home.join(suffix)
            } else {
                PathBuf::from(&cwd)
            };
            options["cwd"] = json!(expanded);
        } else if actor["kind"] == "agent" {
            options["cwd"] = json!(self.cwd(required(actor, "agentId")?).await?);
        } else if let Some(options) = options.as_object_mut() {
            options.remove("cwd");
        }
        let app = self.app()?;
        let mut selected = Vec::new();
        let include_background = options["includeBackground"] == true;
        let mut background_by_workspace = HashMap::new();
        for snapshot in self.list_snapshots().await? {
            if snapshot["internal"] == true
                || snapshot["_live"] != true && snapshot["_providerAvailable"] == false
            {
                continue;
            }
            if options["includeArchived"] != true && snapshot["archivedAt"].is_string() {
                continue;
            }
            if !include_background && let Some(id) = text(&snapshot, "workspaceId") {
                let background = match background_by_workspace.get(id) {
                    Some(&flag) => flag,
                    None => {
                        let flag = app
                            .projects
                            .workspace(id)
                            .await?
                            .is_some_and(|w| w["background"] == true);
                        background_by_workspace.insert(id.to_owned(), flag);
                        flag
                    }
                };
                if background {
                    continue;
                }
            }
            selected.push(snapshot);
        }
        select_agent_list_items(selected, &options)
    }
    async fn timeline_cell(&self, id: &str) -> Result<Arc<AgentCell>> {
        self.ensure_loaded(id).await
    }
    pub async fn timeline(&self, id: &str, options: &Value) -> Result<Value> {
        let cell = self.timeline_cell(id).await?;
        let options = options.clone();
        cell.read_timeline(move |timeline| timeline.page(&options))
            .await
    }
    pub async fn timeline_items(&self, id: &str) -> Result<Vec<Value>> {
        self.read_item_view(id, Timeline::all_items).await
    }
    pub(super) async fn timeline_size(&self, id: &str) -> Result<usize> {
        self.read_item_view(id, Timeline::checked_len).await
    }
    // An empty saved checkpoint still falls back to loading native history.
    // Count and suffix queries must select the same projection as all_items.
    pub(super) async fn read_item_view<T: Send + 'static>(
        &self,
        id: &str,
        read: impl FnOnce(&Timeline) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        use std::ops::ControlFlow;
        if let Ok(cell) = self.cell(id).await {
            return cell.read_timeline(read).await;
        }
        let path = self.timeline_path(id)?;
        let saved_id = id.to_owned();
        let saved = tokio::task::spawn_blocking(move || -> Result<_> {
            if Timeline::checkpoint_exists(&path, &saved_id)? {
                let saved = Timeline::open_saved(&path, &saved_id)?;
                if saved.next_seq() > 1 {
                    return Ok(ControlFlow::Break(read(&saved)?));
                }
            }
            Ok(ControlFlow::Continue(read))
        })
        .await??;
        match saved {
            ControlFlow::Break(value) => Ok(value),
            ControlFlow::Continue(read) => self.timeline_cell(id).await?.read_timeline(read).await,
        }
    }
    pub async fn timeline_search(&self, id: &str, options: &Value) -> Result<Value> {
        let options = options.clone();
        self.read_projection(id, move |timeline| timeline.search(&options))
            .await
    }
    pub async fn timeline_prompts(&self, id: &str) -> Result<Value> {
        self.read_projection(id, Timeline::prompts).await
    }
    /// A detail tap observes a retained row. It never prepares a provider,
    /// replays the child's history, or enumerates the parent's other children.
    pub(super) async fn timeline_tool_detail(&self, id: &str, request: &Value) -> Result<Value> {
        let epoch = required(request, "epoch")?.to_owned();
        let call = required(request, "callId")?.to_owned();
        let seq = request["seq"]
            .as_i64()
            .context("Invalid tool detail sequence")?;
        let read = move |timeline: &Timeline| timeline.tool_detail(&epoch, seq, &call);
        let item = if let Some(child) = text(request, "subagentId") {
            let root = self.subagent_root(id).await?;
            let store = self.subagent_store.clone();
            let (parent, child) = (id.to_owned(), child.to_owned());
            tokio::task::spawn_blocking(move || {
                store
                    .lock()
                    .map_err(|_| anyhow!("Subagent lock poisoned"))?
                    .read_persisted(&root, &parent, &child, read)
            })
            .await??
        } else {
            self.observe_retained(id, read).await?
        }
        .context("The tool call is no longer in this timeline")?;
        if item["metadata"]["toolDetailDeferred"] == true {
            bail!("The original tool result is unavailable");
        }
        Ok(item)
    }
    pub async fn append_timeline(&self, id: &str, item: Value) -> Result<Value> {
        let cell = self.ensure_loaded(id).await?;
        let provider = cell.data.lock().await.snapshot["provider"].clone();
        let row = self
            .append_to_cell(id, &cell, item.clone(), &json!({}))
            .await?;
        self.publish_stream(
            id,
            &cell,
            json!({"type":"timeline","provider":provider,"item":item}),
            Some(row.clone()),
        )
        .await?;
        let epoch = cell
            .timeline
            .lock()
            .map_err(|_| anyhow!("Timeline lock poisoned"))?
            .epoch()
            .to_owned();
        Ok(json!({"seq":row["seq"],"epoch":epoch}))
    }
    pub async fn last_assistant_message(&self, id: &str) -> Result<Option<String>> {
        if let Ok(cell) = self.cell(id).await {
            return cell.read_timeline(Timeline::last_assistant_message).await;
        }
        let path = self.timeline_path(id)?;
        let agent_id = id.to_owned();
        // Finish/attention observers must not start a provider to discover that
        // an agent has no saved assistant message.
        tokio::task::spawn_blocking(move || {
            if !Timeline::checkpoint_exists(&path, &agent_id)? {
                return Ok(None);
            }
            Timeline::open_saved(&path, &agent_id)?.last_assistant_message()
        })
        .await?
    }
    pub(super) async fn last_assistant_preview(&self, id: &str) -> Option<String> {
        match self.last_assistant_message(id).await {
            Ok(message) => message,
            Err(error) => {
                tracing::warn!(agent_id = id, %error, "Could not read assistant preview for notification");
                None
            }
        }
    }
    pub async fn activity(&self, id: &str, options: &Value) -> Result<Vec<Value>> {
        crate::activity::curate_projected(&self.timeline_items(id).await?, options)
    }
    pub async fn fork_context(&self, id: &str, options: &Value) -> Result<Value> {
        let snapshot = self
            .agent_snapshot(id)
            .await?
            .ok_or_else(|| anyhow!("Unknown agent '{id}'"))?;
        let native_omp = if options["structuredHandoff"] == true
            && snapshot["archivedAt"].is_null()
            && let Some(provider) = text(&snapshot, "provider")
        {
            self.app()?
                .providers
                .entry(provider)
                .is_ok_and(|entry| entry.spec.family == "omp")
        } else {
            false
        };
        let mut input = json!({"agentTitle":snapshot["title"],"cwd":snapshot["cwd"],
            "structuredHandoff":options["structuredHandoff"],"boundaryMessageId":options["boundaryMessageId"]});
        if !options["boundaryCursor"].is_null() {
            input["cursorBoundary"] = json!({"cursor":options["boundaryCursor"]});
        }
        self.read_item_view(id, move |timeline| {
            if let Some(boundary) = input.get_mut("cursorBoundary") {
                boundary["timelineEpoch"] = json!(timeline.epoch());
            }
            let mut result = crate::activity::build_projected_fork_context(&input, timeline)?;
            if result["handoff"].is_object() {
                result["handoff"]["nativeOmp"] = json!(native_omp);
            }
            Ok(result)
        })
        .await
    }
    /// Validates a public parent and returns the persisted subagent storage
    /// root. Child descriptors and bodies are read without starting the parent.
    async fn subagent_root(&self, id: &str) -> Result<PathBuf> {
        let snapshot = self
            .agent_snapshot(id)
            .await?
            .ok_or_else(|| anyhow!("Unknown parent agent"))?;
        if snapshot["internal"] == true {
            bail!("Unknown parent agent");
        }
        Ok(self.app()?.home.join("agent-subagents"))
    }
    /// A listing that would omit an unreadable child is an error, never a
    /// shorter success; the child's stored row is left as found.
    pub async fn subagents(&self, id: &str) -> Result<Vec<Value>> {
        self.subagents_for_view(id, None).await
    }
    pub(super) async fn subagents_for_view(
        &self,
        id: &str,
        view: Option<&str>,
    ) -> Result<Vec<Value>> {
        let root = self.subagent_root(id).await?;
        let view = view.map(str::to_owned);
        let store = self.subagent_store.clone();
        let id = id.to_owned();
        let listed: Vec<Value> = tokio::task::spawn_blocking(move || {
            let (subagents, unavailable) = store
                .lock()
                .map_err(|_| anyhow!("Subagent lock poisoned"))?
                .list_view(&root, &id, view.as_deref())?;
            match unavailable.into_iter().next() {
                Some(error) => Err(anyhow::Error::from(error)),
                None => Ok(subagents),
            }
        })
        .await??;
        Ok(listed
            .into_iter()
            .map(|descriptor| {
                let mut descriptor = timeline::public_subagent(descriptor);
                self.overlay_subagent_refresh(&mut descriptor);
                descriptor
            })
            .collect())
    }
    /// Deletes finished provider subagents of a public parent: their stored
    /// descriptors and histories go, a per-parent tombstone keeps replayed
    /// history and later provider events from restoring them, and every
    /// client is told through the existing `remove` update. Running, unknown
    /// and unreadable children are reported as skipped with a reason.
    pub async fn delete_subagents(&self, parent: &str, ids: Vec<String>) -> Result<Value> {
        let root = self.subagent_root(parent).await?;
        let store = self.subagent_store.clone();
        let owner = parent.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            store
                .lock()
                .map_err(|_| anyhow!("Subagent lock poisoned"))?
                .delete_persisted(&root, &owner, &ids)
        })
        .await??;
        for id in &result.deleted {
            self.emit_subagent_output(
                parent,
                false,
                json!({"type":"remove","parentAgentId":parent,"subagentId":id}),
            )
            .await?;
        }
        let skipped: Vec<Value> = result
            .skipped
            .into_iter()
            .map(|(id, reason)| json!({"id":id,"reason":reason}))
            .collect();
        Ok(json!({"deleted":result.deleted,"skipped":skipped}))
    }
    /// Pages one child without listing (or hydrating) its siblings.
    pub async fn subagent_timeline(
        &self,
        parent: &str,
        id: &str,
        options: &Value,
    ) -> Result<Value> {
        let root = self.subagent_root(parent).await?;
        self.read_subagent(&root, parent, id, options).await
    }
    /// The public workspace projection uses durable membership, then overlays only
    /// those live cells. Internal-only cells have no directory contribution.
    pub async fn list_workspace_snapshots(&self, workspace: &str) -> Result<Vec<Value>> {
        let records = self.storage()?.list_workspace(workspace).await?;
        let cells = {
            let cells = self.agents.read().await;
            records
                .into_iter()
                .map(|record| {
                    let cell = text(&record, "id").and_then(|id| cells.get(id)).cloned();
                    (record, cell)
                })
                .collect::<Vec<_>>()
        };
        let mut snapshots = Vec::with_capacity(cells.len());
        for (record, cell) in cells {
            let mut snapshot = self.stored_snapshot(record);
            if let Some(cell) = cell {
                match cell.data.try_lock() {
                    Ok(data) if data.ready && data.snapshot["workspaceId"] == workspace => {
                        snapshot = data.snapshot.clone();
                        self.overlay_preparation(&mut snapshot, data.serves_runtime());
                    }
                    _ => snapshot["snapshotAvailability"] = json!("last_persisted"),
                }
            }
            if snapshot["_live"] == false {
                reconcile_stored_owner(&mut snapshot);
                self.overlay_preparation(&mut snapshot, false);
            }
            snapshots.push(snapshot);
        }
        Ok(snapshots)
    }
    /// Match the global listing's nonblocking parent observation, including a
    /// temporarily locked internal parent with no durable fallback (absent).
    pub async fn directory_parent_snapshot(&self, id: &str) -> Result<Option<Value>> {
        let cell = { self.agents.read().await.get(id).cloned() };
        let mut unavailable = false;
        if let Some(cell) = cell {
            if let Ok(data) = cell.data.try_lock()
                && data.ready
            {
                let mut snapshot = data.snapshot.clone();
                self.overlay_preparation(&mut snapshot, data.serves_runtime());
                return Ok(Some(snapshot));
            }
            unavailable = true;
        }
        Ok(self.storage()?.get(id).await?.map(|record| {
            let mut snapshot = self.stored_snapshot(record);
            if unavailable {
                snapshot["snapshotAvailability"] = json!("last_persisted");
            }
            reconcile_stored_owner(&mut snapshot);
            self.overlay_preparation(&mut snapshot, false);
            snapshot
        }))
    }
    /// Descriptors of every public parent's subagents, plus each parent catalog
    /// or child descriptor that could not be read. A non-empty second list
    /// means the first is incomplete; callers must surface that, not treat the
    /// missing parents as having no subagents.
    pub async fn list_provider_subagent_activity(
        &self,
    ) -> Result<(Vec<Value>, Vec<timeline::SubagentStorageUnavailable>)> {
        self.list_provider_subagent_activity_from_snapshots(&self.list_snapshots().await?)
            .await
    }
    /// `list_provider_subagent_activity` over snapshots the caller already listed.
    pub async fn list_provider_subagent_activity_from_snapshots(
        &self,
        snapshots: &[Value],
    ) -> Result<(Vec<Value>, Vec<timeline::SubagentStorageUnavailable>)> {
        let public: HashSet<String> = snapshots
            .iter()
            .filter(|snapshot| snapshot["internal"] != true)
            .filter_map(|s| text(s, "id").map(str::to_owned))
            .collect();
        let store = self.subagent_store.clone();
        let root = self.app()?.home.join("agent-subagents");
        tokio::task::spawn_blocking(move || {
            let (subagents, unavailable) = store
                .lock()
                .map_err(|_| anyhow!("Subagent lock poisoned"))?
                .list_persisted_parents(&root, public.iter().map(String::as_str));
            Ok((
                subagents
                    .into_iter()
                    .map(timeline::public_subagent)
                    .collect(),
                unavailable,
            ))
        })
        .await?
    }
    pub async fn workspace_last_user_message_times(&self) -> Result<BTreeMap<String, String>> {
        Ok(Self::workspace_last_user_message_times_from_snapshots(
            &self.list_snapshots().await?,
        ))
    }
    /// `workspace_last_user_message_times` over snapshots the caller already listed.
    pub fn workspace_last_user_message_times_from_snapshots(
        snapshots: &[Value],
    ) -> BTreeMap<String, String> {
        let mut times = BTreeMap::new();
        for record in snapshots {
            if record["internal"] == true {
                continue;
            }
            if let (Some(workspace), Some(time)) = (
                text(record, "workspaceId"),
                text(record, "lastUserMessageAt"),
            ) {
                let latest = times
                    .entry(workspace.to_owned())
                    .or_insert_with(|| time.to_owned());
                if time > latest.as_str() {
                    *latest = time.to_owned();
                }
            }
        }
        times
    }
    pub async fn commands(&self, id: Option<&str>, config: &Value) -> Result<Vec<Value>> {
        if let Some(id) = id
            && let Some(snapshot) = self.agent_snapshot(id).await?
            && !snapshot["archivedAt"].is_string()
        {
            let cell = self.ensure_loaded(id).await?;
            let session = cell
                .data
                .lock()
                .await
                .session
                .clone()
                .ok_or_else(|| anyhow!("Agent has no session"))?;
            return session.list_commands().await;
        }
        self.list_draft_commands(config).await
    }
    pub async fn list_draft_commands(&self, config: &Value) -> Result<Vec<Value>> {
        let config = self.normalize_config(config.clone(), false).await?;
        if text(&config, "model").is_none() {
            return Ok(Vec::new());
        }
        let app = self.app()?;
        let provider = app.providers.get(required(&config, "provider")?)?;
        if !provider
            .is_available(json!({}), app.cancel.child_token())
            .await?
        {
            bail!("Provider is unavailable");
        }
        provider.list_commands(&config).await
    }
    pub async fn features(&self, id: Option<&str>, config: &Value) -> Result<Vec<Value>> {
        if let Some(id) = id
            && let Some(session) = self.session(id).await?
        {
            return Ok(session.features().to_vec());
        }
        self.list_draft_features(config).await
    }
    pub async fn list_draft_features(&self, config: &Value) -> Result<Vec<Value>> {
        let config = self.normalize_config(config.clone(), false).await?;
        let app = self.app()?;
        let provider_id = required(&config, "provider")?;
        let provider = app.providers.get(provider_id)?;
        if !provider
            .is_available(json!({}), app.cancel.child_token())
            .await?
        {
            bail!("Provider '{provider_id}' is not available. Please ensure the CLI is installed.");
        }
        provider.list_features(&config).await
    }
    pub async fn import_sessions(&self, options: &Value) -> Result<Value> {
        let listing = self.recent_provider_sessions(options).await?;
        let mut result = json!({});
        result["entries"] = Value::Array(listing.sessions.clone());
        result["sessions"] = Value::Array(listing.sessions);
        result["filteredAlreadyImportedCount"] = Value::from(listing.filtered);
        result["providerErrors"] = Value::Array(listing.errors);
        Ok(result)
    }
    pub(super) async fn recent_provider_sessions(
        &self,
        options: &Value,
    ) -> Result<SessionListings> {
        let app = self.app()?;
        let filter = options["providers"].as_array();
        let limit = options["limit"].as_u64().unwrap_or(20) as usize;
        let stored = self.list_snapshots().await?;
        let mut imported = HashMap::<String, ImportedHandles>::new();
        let since = match options.get("since") {
            Some(value) if !value.is_null() && value != "" => {
                let value = value.as_str().ok_or_else(|| {
                    anyhow!("invalid_since: Invalid recent provider sessions since")
                })?;
                Some(super::date_parse::parse_date(value)?.ok_or_else(|| {
                    anyhow!("invalid_since: Invalid recent provider sessions since")
                })?)
            }
            _ => None,
        };
        let search = text(options, "query")
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_lowercase);
        for record in stored {
            if record["archivedAt"].is_string() {
                continue;
            }
            if let Some(provider) = text(&record, "provider") {
                if filter.is_some_and(|filter| {
                    !filter.iter().any(|value| value.as_str() == Some(provider))
                }) {
                    continue;
                }
                let handles = imported.entry(provider.to_owned()).or_default();
                if let Some(handle) = text(&record["persistence"], "sessionId") {
                    handles.sessions.insert(handle.to_owned());
                }
                if let Some(handle) = text(&record["persistence"], "nativeHandle") {
                    handles.native.insert(handle.to_owned());
                }
            }
        }
        let listing_limit = if search.is_some() {
            500
        } else {
            let imported_sessions = imported
                .values()
                .map(|handles| handles.sessions.len())
                .sum();
            limit.saturating_add(imported_sessions)
        };
        let mut query = json!({"limit":listing_limit});
        if let Some(cwd) = options.get("cwd") {
            query["cwd"] = cwd.clone();
        }
        if let Some(search) = &search {
            query["query"] = json!(search);
            query["scanLimit"] = json!(500);
        }
        let mut pending = Vec::new();
        for provider in app.providers.entries() {
            let id = provider.spec.id.as_str();
            if filter.is_some_and(|filter| !filter.iter().any(|value| value.as_str() == Some(id))) {
                continue;
            }
            if provider.client.capabilities()["supportsSessionListing"] != true {
                continue;
            }
            let query = query.clone();
            let handle = tokio::spawn({
                let client = provider.client.clone();
                async move {
                    tokio::time::timeout(
                        Duration::from_secs(90),
                        client.list_importable_sessions(query),
                    )
                    .await
                }
            });
            pending.push((provider, handle));
        }
        let mut listing = SessionListings::default();
        for (provider, handle) in pending {
            let id = provider.spec.id.as_str();
            let label = text(&provider.definition, "label").unwrap_or(id);
            match handle.await {
                Ok(Ok(Ok(found))) => listing.add(id, label, found),
                Ok(Ok(Err(error))) => listing.error(id, error.to_string()),
                Ok(Err(_)) => listing.error(
                    id,
                    format!(
                        "Timed out listing importable sessions for provider '{id}' after 90000ms"
                    ),
                ),
                Err(error) => listing.error(id, error.to_string()),
            }
        }
        if let Some(query) = &search {
            listing.retain_search_matches(query);
        }
        listing
            .sessions
            .sort_by_cached_key(|session| std::cmp::Reverse(timestamp(&session["lastActivityAt"])));
        listing.sessions.truncate(listing_limit);
        let mut entries = Vec::new();
        for session in listing.sessions {
            if let Some(cwd) = text(options, "cwd")
                && !same_cwd(
                    Path::new(cwd),
                    Path::new(text(&session, "cwd").unwrap_or("")),
                )
                .await
            {
                continue;
            }
            if since.is_some_and(|since| timestamp(&session["lastActivityAt"]) < since) {
                continue;
            }
            if text(&session, "firstPromptPreview").is_some_and(|prompt| {
                prompt
                    .trim_start()
                    .starts_with("Generate metadata for a coding agent based on the user prompt.")
            }) {
                continue;
            }
            let provider = session["provider"].as_str().unwrap();
            let handle = session["providerHandleId"].as_str().unwrap();
            if imported.get(provider).is_some_and(|handles| {
                handles.sessions.contains(handle) || handles.native.contains(handle)
            }) {
                listing.filtered += 1;
            } else if entries.len() < limit {
                entries.push(session);
            }
        }
        listing.sessions = entries;
        Ok(listing)
    }
    pub async fn import_provider_session(&self, actor: &Value, mut input: Value) -> Result<Value> {
        let provider = text(&input, "providerId")
            .or_else(|| text(&input, "provider"))
            .ok_or_else(|| anyhow!("Import requires providerId and providerHandleId"))?
            .to_owned();
        let handle = text(&input, "providerHandleId")
            .or_else(|| text(&input, "sessionId"))
            .ok_or_else(|| anyhow!("Import requires providerId and providerHandleId"))?
            .to_owned();
        let cwd = required(&input, "cwd")?.to_owned();
        let matching = self
            .storage()?
            .list_by_provider_session(&provider, &handle)
            .await?;
        let key = matching
            .first()
            .and_then(|record| text(record, "id"))
            .map(|id| format!("import\0agent\0{id}"))
            .unwrap_or_else(|| format!("import\0handle\0{provider}\0{handle}"));
        let lane = self.lane(&key).await;
        let _lane = lane.lock().await;
        let records = self
            .storage()?
            .list_by_provider_session(&provider, &handle)
            .await?;
        if records
            .iter()
            .any(|record| !record["archivedAt"].is_string())
        {
            bail!("Provider session is already imported: {handle}");
        }
        let app = self.app()?;
        let requested = text(&input, "workspaceId").map(str::to_owned);
        let placement_cwd = PathBuf::from(&cwd);
        app.projects
            .run_in_import_workspace(
                &placement_cwd,
                requested.as_deref(),
                |workspace| async move {
                    let workspace_id = required(&workspace, "workspaceId")?.to_owned();
                    input["provider"] = json!(provider);
                    input["providerHandleId"] = json!(handle);
                    input["workspaceId"] = json!(workspace_id);
                    let snapshot = if let Some(record) = records.first() {
                        if !same_cwd(Path::new(&cwd), Path::new(required(record, "cwd")?)).await {
                            bail!("Provider session cwd does not match import cwd: {handle}");
                        }
                        let id = required(record, "id")?;
                        let mut labels = input.get("labels").cloned().unwrap_or(json!({}));
                        if record["labels"].get("paseo.parent-agent-id").is_some()
                            || labels.get("paseo.parent-agent-id").is_some()
                        {
                            let parent = text(&labels, "paseo.parent-agent-id")
                                .map(str::trim)
                                .filter(|parent| !parent.is_empty())
                                .map(str::to_owned);
                            labels["paseo.parent-agent-id"] = json!(parent);
                        }
                        self.unarchive(id, &json!({"workspaceId":workspace_id,"labels":labels}))
                            .await?;
                        match self.resume(id, json!({}), false).await {
                            Ok(snapshot) => snapshot,
                            Err(error) => {
                                self.storage()?.upsert(record.clone()).await?;
                                return Err(error);
                            }
                        }
                    } else {
                        self.import_session(input).await?
                    };
                    let id = required(&snapshot, "id")?;
                    let _ = actor;
                    Ok(json!({"timelineSize":self.timeline_size(id).await?,"snapshot":snapshot}))
                },
            )
            .await
    }
}
#[derive(Default)]
struct ImportedHandles {
    sessions: HashSet<String>,
    native: HashSet<String>,
}

#[derive(Default)]
pub(super) struct SessionListings {
    sessions: Vec<Value>,
    errors: Vec<Value>,
    filtered: usize,
}
impl SessionListings {
    pub(super) fn into_wire(self) -> Value {
        let entries = self
            .sessions
            .into_iter()
            .map(|mut session| {
                Value::Object(
                    [
                        "providerId",
                        "providerLabel",
                        "providerHandleId",
                        "cwd",
                        "title",
                        "firstPromptPreview",
                        "lastPromptPreview",
                        "lastActivityAt",
                    ]
                    .into_iter()
                    .filter_map(|key| {
                        session
                            .get_mut(key)
                            .map(|value| (key.to_owned(), value.take()))
                    })
                    .collect(),
                )
            })
            .collect();
        let mut payload = json!({});
        payload["entries"] = Value::Array(entries);
        if self.filtered > 0 {
            payload["filteredAlreadyImportedCount"] = Value::from(self.filtered);
        }
        if !self.errors.is_empty() {
            payload["providerErrors"] = Value::Array(self.errors);
        }
        payload
    }

    fn retain_search_matches(&mut self, query: &str) {
        let mut buffer = String::new();
        self.sessions.retain(|session| {
            let cwd = session["cwd"].as_str().unwrap();
            let basename = cwd
                .rsplit(['/', '\\'])
                .find(|part| !part.is_empty())
                .unwrap_or("");
            ["title", "firstPromptPreview", "lastPromptPreview"]
                .iter()
                .filter_map(|key| text(session, key))
                .chain(std::iter::once(basename))
                .any(|value| lowercase_for_search(value, &mut buffer).contains(query))
        });
    }

    fn error(&mut self, provider: &str, message: String) {
        self.errors
            .push(json!({"provider":provider,"message":message}));
    }

    fn add(&mut self, provider: &str, label: &str, sessions: Vec<Value>) {
        for (index, mut session) in sessions.into_iter().enumerate() {
            let invalid = ["providerHandleId", "cwd", "lastActivityAt"]
                .into_iter()
                .find(|key| !session[*key].is_string())
                .or_else(|| {
                    ["title", "firstPromptPreview", "lastPromptPreview"]
                        .into_iter()
                        .find(|key| {
                            !session
                                .get(*key)
                                .is_some_and(|v| v.is_null() || v.is_string())
                        })
                });
            if let Some(key) = invalid {
                self.error(
                    provider,
                    format!("Invalid {key} in provider session row {}", index + 1),
                );
                continue;
            }
            session["provider"] = json!(provider);
            session["providerId"] = json!(provider);
            session["providerLabel"] = json!(label);
            self.sessions.push(session);
        }
    }
}

async fn same_cwd(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (
        tokio::fs::canonicalize(left).await,
        tokio::fs::canonicalize(right).await,
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_provider_session_does_not_hide_valid_rows() {
        let row = |handle| {
            json!({
                "providerHandleId":handle,"cwd":"/work","title":null,
                "firstPromptPreview":null,"lastPromptPreview":"done","lastActivityAt":"2026-01-01T00:00:00Z"
            })
        };
        let mut listing = SessionListings::default();
        listing.add(
            "first",
            "First",
            vec![row(Value::Null), row(json!("healthy"))],
        );
        listing.add("second", "Second", vec![row(json!("other"))]);

        assert_eq!(
            listing
                .sessions
                .iter()
                .map(|row| row["providerHandleId"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["healthy", "other"]
        );
        assert_eq!(
            listing.errors,
            [
                json!({"provider":"first","message":"Invalid providerHandleId in provider session row 1"})
            ]
        );
    }

    #[test]
    fn recent_search_matches_previews_and_only_the_cwd_basename_in_source_order() {
        let mut listing = SessionListings {
            sessions: vec![
                json!({"cwd":"/other", "title":"other", "lastPromptPreview":"ΟΣ"}),
                json!({"cwd":"/ΟΣ/other", "firstPromptPreview":"ΟΣΑ"}),
                json!({"cwd":"C:\\root\\ΟΣ\\"}),
                json!({"cwd":"/other", "title":"ΟΣ"}),
            ],
            ..SessionListings::default()
        };
        listing.retain_search_matches("ος");
        assert_eq!(
            listing.sessions,
            [
                json!({"cwd":"/other", "title":"other", "lastPromptPreview":"ΟΣ"}),
                json!({"cwd":"C:\\root\\ΟΣ\\"}),
                json!({"cwd":"/other", "title":"ΟΣ"}),
            ]
        );
    }

    #[test]
    fn recent_sessions_wire_only_includes_public_fields_and_nonempty_diagnostics() {
        let mut listing = SessionListings::default();
        listing.add(
            "provider",
            "Provider",
            vec![json!({
                "providerHandleId":"id","cwd":"/work","title":null,
                "firstPromptPreview":"first","lastPromptPreview":null,
                "lastActivityAt":"2026-01-01T00:00:00Z","private":"not public"
            })],
        );
        assert_eq!(
            listing.into_wire().to_string(),
            r#"{"entries":[{"providerId":"provider","providerLabel":"Provider","providerHandleId":"id","cwd":"/work","title":null,"firstPromptPreview":"first","lastPromptPreview":null,"lastActivityAt":"2026-01-01T00:00:00Z"}]}"#
        );
        let mut listing = SessionListings {
            filtered: 2,
            ..SessionListings::default()
        };
        listing.error("provider", "unavailable".into());
        assert_eq!(
            listing.into_wire(),
            json!({
                "entries":[], "filteredAlreadyImportedCount":2,
                "providerErrors":[{"provider":"provider","message":"unavailable"}]
            })
        );
    }

    #[test]
    fn list_page_filters_projected_snapshots_and_keeps_stable_cutoff_ties() {
        let agents = vec![
            json!({"id":"outside", "cwd":"/workshop", "status":"idle"}),
            json!({"id":"old", "cwd":"/work", "status":"idle", "archivedAt":"2000-01-01T00:00:00Z"}),
            json!({"id":"wrong", "cwd":"/work", "status":"running"}),
            json!({"id":"first", "cwd":"/work/a", "status":"idle", "updatedAt":"invalid"}),
            json!({"id":"second", "cwd":"/work", "status":"idle"}),
            json!({"id":"attention", "cwd":"/work", "lastStatus":"idle", "config":{"model":"configured"},
                "attention":{"requiresAttention":true}, "runtimeInfo":{"model":"active"}}),
        ];
        for limit in [2, -1] {
            let page = select_agent_list_items(
                agents.clone(),
                &json!({"cwd":"/work","statuses":["idle"],"limit":limit}),
            )
            .unwrap();
            assert_eq!(
                page.iter()
                    .map(|r| r["id"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["attention", "first"]
            );
            assert_eq!(page[0]["model"], "active");
            assert!(page[0].get("config").is_none());
        }
    }

    #[test]
    #[ignore = "local and remote list_agents selection timing"]
    fn perf_agent_list_selection() {
        let agents: Vec<_> = (0..2048).map(|n| {
            let id = n * 997 % 2048;
            let time = chrono::DateTime::from_timestamp(1_700_000_000 + id, 0).unwrap().to_rfc3339();
            json!({"id":format!("agent-{id}"),"status":"idle","updatedAt":time,
                "createdAt":"2023-01-01T00:00:00Z","cwd":"/work","runtimeInfo":{"model":"selected"}})
        }).collect();
        let options = json!({"cwd":"/work","limit":20});
        for _ in 0..5 {
            let input = agents.clone();
            let start = std::time::Instant::now();
            let page = select_agent_list_items(input, &options).unwrap();
            eprintln!("agent list 20 of 2048: {:?}", start.elapsed());
            for (index, row) in (0..20).zip(&page) {
                assert_eq!(row["id"], format!("agent-{}", 2047 - index));
                assert_eq!(row["model"], "selected");
            }
            assert_eq!(page.len(), 20);
        }
    }
}
