//! Project mission cards. A queued wave owns only the ready cards the user selected;
//! accepting a review never authorizes another wave unless explicitly requested.
use super::{AgentManager, is_busy, required, storage, text};
use crate::{state::AppState, transport::RequestContext};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

const MAX_TASKS: usize = 64;
const MAX_PARALLEL: usize = 6;
const MAX_BYTES: usize = 2 * 1024 * 1024;
const LABEL: &str = "passession.mission-attempt";
static LOCKS: LazyLock<storage::KeyLocks> = LazyLock::new(storage::KeyLocks::default);
static LIVE: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

fn timestamp() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Lane {
    Backlog,
    Running,
    Review,
    Done,
    Blocked,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Outcome {
    Starting,
    Working,
    Completed,
    Failed,
    Canceled,
    Interrupted,
    Replaced,
    Unavailable,
    NotStarted,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Attempt {
    agent_id: String,
    turn_id: Option<String>,
    provider: String,
    model: String,
    reported_model: Option<String>,
    started_at: i64,
    finished_at: Option<i64>,
    outcome: Outcome,
    input_tokens: Option<f64>,
    output_tokens: Option<f64>,
    cost: Option<f64>,
    #[serde(skip_deserializing)]
    approvals: usize,
}

impl Attempt {
    fn new(spec: &Spec) -> Self {
        Self {
            agent_id: Uuid::new_v4().to_string(),
            turn_id: None,
            provider: spec.provider.clone(),
            model: spec.model.clone(),
            reported_model: None,
            started_at: timestamp(),
            finished_at: None,
            outcome: Outcome::Starting,
            input_tokens: None,
            output_tokens: None,
            cost: None,
            approvals: 0,
        }
    }

    fn observe(&mut self, snapshot: &Value) -> Outcome {
        let turn = text(snapshot, "activeTurnId").or_else(|| text(snapshot, "lastTurnId"));
        if let Some(expected) = self.turn_id.as_deref() {
            if turn.is_some_and(|id| id != expected) {
                return Outcome::Replaced;
            }
        } else {
            self.turn_id = turn.map(str::to_owned);
        }
        let usage = &snapshot["lastUsage"];
        self.input_tokens = usage["inputTokens"].as_f64().or(self.input_tokens);
        self.output_tokens = usage["outputTokens"].as_f64().or(self.output_tokens);
        self.cost = usage["totalCostUsd"].as_f64().or(self.cost);
        self.approvals = snapshot["pendingPermissions"]
            .as_array()
            .map_or(0, Vec::len);
        if let Some(model) = text(&snapshot["runtimeInfo"], "model").filter(|m| valid_name(m, 256))
        {
            self.reported_model = Some(model.to_owned());
        }
        if is_busy(snapshot) || self.approvals > 0 {
            return Outcome::Working;
        }
        let outcome = match text(snapshot, "lastTurnOutcome") {
            Some("turn_completed") => Outcome::Completed,
            Some("turn_failed") => Outcome::Failed,
            Some("turn_canceled") => Outcome::Canceled,
            _ => Outcome::Interrupted,
        };
        self.finished_at = text(snapshot, "lastActivityAt")
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.timestamp_millis())
            .filter(|t| *t >= self.started_at && *t <= timestamp());
        outcome
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    title: String,
    brief: String,
    provider: String,
    model: String,
    scopes: Vec<String>,
    depends: Vec<u32>,
}

fn valid_name(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn valid_path(path: &str) -> bool {
    valid_name(path, 320)
        && !path.contains(['\\', ':', '*', '?', '[', ']'])
        && (path == "." || path.split('/').all(|part| !matches!(part, "" | "." | "..")))
}

impl Spec {
    fn validate(&self) -> Result<()> {
        ensure!(
            valid_name(&self.title, 192),
            "Enter a title of up to 192 bytes"
        );
        ensure!(
            self.brief.len() <= 8192 && !self.brief.contains('\0'),
            "Instructions exceed 8192 bytes or contain NUL"
        );
        ensure!(
            valid_name(&self.provider, 128) && valid_name(&self.model, 256),
            "Select a provider and model"
        );
        ensure!(
            self.scopes.len() <= 16 && self.scopes.iter().all(|s| valid_path(s)),
            "Use up to 16 relative paths without wildcards, or . for the directory"
        );
        ensure!(
            self.depends.len() <= MAX_TASKS
                && self.depends.iter().collect::<HashSet<_>>().len() == self.depends.len(),
            "Invalid or repeated prerequisite"
        );
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Task {
    id: u32,
    workspace_id: String,
    cwd: String,
    spec: Spec,
    lane: Lane,
    wave: Option<String>,
    tries: u32,
    attempts: Vec<Attempt>,
}

impl Task {
    fn locked(&self) -> bool {
        self.wave.is_some() || self.lane == Lane::Running
    }

    fn belongs(&self, workspace: &str, cwd: &str) -> bool {
        self.workspace_id == workspace && self.cwd == cwd
    }

    fn owns(&self, snapshot: &Value, id: &str) -> bool {
        snapshot["id"] == id
            && snapshot["labels"][LABEL] == id
            && snapshot["workspaceId"] == self.workspace_id
            && snapshot["cwd"] == self.cwd
    }

    fn record(&mut self, outcome: Outcome) {
        let run = self.attempts.last_mut().unwrap();
        run.outcome = outcome;
        if matches!(outcome, Outcome::Starting | Outcome::Working) {
            return;
        }
        run.finished_at.get_or_insert_with(timestamp);
        run.approvals = 0;
        self.wave = None;
        self.lane = if outcome == Outcome::Completed {
            Lane::Review
        } else {
            Lane::Blocked
        };
    }

    fn conflicts(&self, other: &Task) -> bool {
        self.id != other.id
            && self.cwd == other.cwd
            && self
                .spec
                .scopes
                .iter()
                .any(|left| other.spec.scopes.iter().any(|right| overlap(left, right)))
    }
}

fn overlap(left: &str, right: &str) -> bool {
    if left == "." || right == "." {
        return true;
    }
    let (shorter, longer) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    longer
        .get(..shorter.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(shorter))
        && (shorter.len() == longer.len() || longer.as_bytes()[shorter.len()] == b'/')
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Board {
    revision: String,
    goal: String,
    limit: usize,
    next_id: u32,
    tasks: Vec<Task>,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            revision: String::new(),
            goal: String::new(),
            limit: 2,
            next_id: 1,
            tasks: Vec::new(),
        }
    }
}

impl Board {
    fn index(&self, id: u32) -> Result<usize> {
        self.tasks
            .iter()
            .position(|t| t.id == id)
            .context("Mission card not found")
    }

    fn ready(&self, index: usize) -> bool {
        self.tasks[index].spec.depends.iter().all(|id| {
            self.tasks
                .iter()
                .any(|task| task.id == *id && task.lane == Lane::Done)
        })
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_PARALLEL).contains(&self.limit) && self.tasks.len() <= MAX_TASKS,
            "Invalid mission size"
        );
        ensure!(
            self.goal.is_empty() || valid_name(&self.goal, 256),
            "Goal must be a single line up to 256 bytes"
        );
        let mut ids = HashSet::new();
        for task in &self.tasks {
            ensure!(
                task.id < self.next_id && ids.insert(task.id),
                "Invalid mission card ID"
            );
            task.spec.validate()?;
            ensure!(
                task.lane != Lane::Running || !task.attempts.is_empty(),
                "Missing worker record"
            );
        }
        let mut done = HashSet::new();
        while done.len() < self.tasks.len() {
            let before = done.len();
            for task in &self.tasks {
                ensure!(
                    task.spec.depends.iter().all(|id| ids.contains(id)),
                    "Prerequisite not found"
                );
                if task.spec.depends.iter().all(|id| done.contains(id)) {
                    done.insert(task.id);
                }
            }
            ensure!(done.len() > before, "Mission prerequisites form a cycle");
        }
        for (index, task) in self.tasks.iter().enumerate() {
            if task.locked() || matches!(task.lane, Lane::Done | Lane::Review) {
                ensure!(
                    self.ready(index),
                    "A dependent task is queued, running, in review or done"
                );
            }
        }
        Ok(())
    }

    fn move_to(&mut self, index: usize, lane: Lane) -> Result<()> {
        let task = &mut self.tasks[index];
        ensure!(!task.locked(), "Cancel this worker first");
        ensure!(
            match lane {
                Lane::Running => false,
                Lane::Done => task.lane == Lane::Review,
                Lane::Review => matches!(task.lane, Lane::Backlog | Lane::Done),
                Lane::Blocked | Lane::Backlog => true,
            },
            "Invalid mission move; start a worker or review the task first"
        );
        task.lane = lane;
        self.validate()
    }

    fn enqueue(&mut self, wave: &Wave, single: Option<usize>, after: Option<u32>) -> Result<()> {
        let mut count = 0;
        for i in 0..self.tasks.len() {
            let task = &self.tasks[i];
            let candidate = match single {
                Some(index) => i == index && matches!(task.lane, Lane::Backlog | Lane::Blocked),
                None => {
                    task.lane == Lane::Backlog
                        && after.is_none_or(|id| task.spec.depends.contains(&id))
                }
            };
            if candidate
                && task.belongs(&wave.workspace, &wave.cwd)
                && !task.locked()
                && self.ready(i)
            {
                self.tasks[i].lane = Lane::Backlog;
                self.tasks[i].wave = Some(wave.id.clone());
                count += 1;
            }
        }
        ensure!(
            count > 0,
            "No eligible tasks in this directory; check prerequisites"
        );
        Ok(())
    }

    fn reserve(&mut self, wave: &str) -> Vec<Launch> {
        let mut slots = self.limit.saturating_sub(
            self.tasks
                .iter()
                .filter(|t| t.lane == Lane::Running)
                .count(),
        );
        let mut launches = Vec::new();
        for i in 0..self.tasks.len() {
            if slots == 0 {
                break;
            }
            let task = &self.tasks[i];
            if task.wave.as_deref() != Some(wave)
                || task.lane != Lane::Backlog
                || !self.ready(i)
                || self
                    .tasks
                    .iter()
                    .any(|other| other.lane == Lane::Running && task.conflicts(other))
            {
                continue;
            }
            let task = &mut self.tasks[i];
            let attempt = Attempt::new(&task.spec);
            let scope = if task.spec.scopes.is_empty() {
                "Read only. Do not edit files.".to_owned()
            } else {
                format!(
                    "Only edit these relative paths or their descendants: {}",
                    task.spec.scopes.join(", ")
                )
            };
            let prompt = format!(
                "Work only on the following mission card in the current directory. Do not commit, push, publish, deploy or delegate. If anything requires action outside the declared scope, stop and report it. Report changes, checks and blockers for human review.\n{scope}\n\nGoal: {}\nTask: {}\n{}",
                self.goal, task.spec.title, task.spec.brief
            );
            launches.push(Launch {
                id: task.id,
                agent_id: attempt.agent_id.clone(),
                config: json!({"provider":task.spec.provider,"model":task.spec.model,"title":task.spec.title,"cwd":task.cwd}),
                prompt,
            });
            task.lane = Lane::Running;
            task.tries += 1;
            if task.attempts.len() == 5 {
                task.attempts.remove(0);
            }
            task.attempts.push(attempt);
            slots -= 1;
        }
        launches
    }

    async fn reconcile(&mut self, manager: &AgentManager) -> Result<bool> {
        let mut changed = false;
        for task in &mut self.tasks {
            if !task.locked() {
                continue;
            }
            let live = task
                .wave
                .as_ref()
                .is_some_and(|id| LIVE.lock().unwrap().contains(id));
            if !live && task.wave.take().is_some() {
                changed = true;
            }
            if task.lane != Lane::Running {
                continue;
            }
            let attempt = task.attempts.last().context("Missing worker record")?;
            if live && attempt.outcome == Outcome::Starting {
                continue;
            }
            let snapshot = manager.agent_snapshot(&attempt.agent_id).await?;
            let outcome = match snapshot {
                Some(snapshot) if task.owns(&snapshot, &attempt.agent_id) => {
                    task.attempts.last_mut().unwrap().observe(&snapshot)
                }
                Some(_) => Outcome::Replaced,
                None => Outcome::Interrupted,
            };
            changed |= outcome != Outcome::Working;
            task.record(outcome);
        }
        Ok(changed)
    }

    fn view(&self, app: &AppState) -> Result<Value> {
        let mut data = serde_json::to_value(self)?;
        data["now"] = json!(timestamp());
        data["maxParallel"] = json!(MAX_PARALLEL);
        let mut providers = Vec::new();
        let entries = app.providers.entries();
        for family in ["omp", "codex", "claude"] {
            providers.extend(
                entries
                    .iter()
                    .filter(|e| e.enabled && e.spec.family == family)
                    .map(|e| &e.spec.id),
            );
        }
        data["providers"] = json!(providers);
        for (i, task) in self.tasks.iter().enumerate() {
            let row = &mut data["tasks"][i];
            row.as_object_mut().unwrap().remove("wave");
            row["queued"] = json!(task.wave.is_some() && task.lane == Lane::Backlog);
            row["ready"] = json!(self.ready(i));
            let conflicts: Vec<_> = self
                .tasks
                .iter()
                .filter(|other| {
                    other.lane != Lane::Done && task.lane != Lane::Done && task.conflicts(other)
                })
                .map(|other| other.id)
                .collect();
            row["conflicts"] = json!(conflicts);
        }
        Ok(data)
    }
}

fn file(home: &Path, project: &str) -> PathBuf {
    home.join("missions").join(format!(
        "{}.json",
        hex::encode(Sha256::digest(project.as_bytes()))
    ))
}

async fn load(path: &Path) -> Result<Board> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Board::default()),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(bytes.len() <= MAX_BYTES, "Mission board is too large");
    let board: Board = serde_json::from_slice(&bytes).context("Unreadable mission board")?;
    board.validate()?;
    Ok(board)
}

async fn save(path: &Path, board: &mut Board) -> Result<()> {
    board.validate()?;
    board.revision = Uuid::new_v4().to_string();
    let bytes = serde_json::to_vec(board)?;
    ensure!(
        bytes.len() <= MAX_BYTES,
        "Mission board is too large; remove unused cards"
    );
    storage::atomic_bytes(path, &bytes).await
}

async fn lock(path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    LOCKS.lock(&path.to_string_lossy()).await
}

/// Recovery is observational. An unacknowledged reservation is never resubmitted,
/// even if no agent was persisted between the reservation and the crash.
pub(crate) fn start(app: &Arc<AppState>) {
    let app = app.clone();
    tokio::spawn(async move {
        if let Err(error) = recover(&app).await {
            tracing::warn!(%error, "Cannot enumerate mission boards");
        }
    });
}

async fn recover(app: &AppState) -> Result<()> {
    let mut dir = match tokio::fs::read_dir(app.home.join("missions")).await {
        Ok(dir) => dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    while let Some(entry) = dir.next_entry().await? {
        if app.cancel.is_cancelled() {
            break;
        }
        let path = entry.path();
        if path.extension().is_none_or(|s| s != "json") || !entry.file_type().await?.is_file() {
            continue;
        }
        let result: Result<()> = async {
            let _gate = lock(&path).await;
            let mut board = load(&path).await?;
            if board.reconcile(&app.agents).await? {
                save(&path, &mut board).await?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, "Cannot recover mission board");
        }
    }
    Ok(())
}

struct Launch {
    id: u32,
    agent_id: String,
    config: Value,
    prompt: String,
}

/// No principal is serialized. Only this live owner can convert a queued card to
/// a reservation, and only after committing that reservation can it call create.
struct Wave {
    id: String,
    parent: String,
    project: String,
    workspace: String,
    cwd: String,
    actor: Value,
}

impl Drop for Wave {
    fn drop(&mut self) {
        LIVE.lock().unwrap().remove(&self.id);
    }
}

impl Wave {
    async fn launch(&self, app: &AppState, launch: &Launch) -> Result<(Outcome, Option<String>)> {
        let catalog = models(app, required(&launch.config, "provider")?, &self.cwd).await?;
        if !catalog.iter().any(|m| launch.config["model"] == *m) {
            return Ok((Outcome::Unavailable, None));
        }
        app.projects
            .assert_automation_allowed(&self.workspace)
            .await?;
        let workspace = app
            .projects
            .workspace(&self.workspace)
            .await?
            .context("Missing directory")?;
        let project = app
            .projects
            .project(&self.project)
            .await?
            .context("Missing project")?;
        ensure!(project["archivedAt"].is_null(), "Mission project archived");
        let parent = app
            .agents
            .agent_snapshot(&self.parent)
            .await?
            .context("Missing parent session")?;
        app.agents.authorize(&self.actor, &self.parent).await?;
        ensure!(
            workspace["projectId"] == self.project
                && super::desk::in_directory(&workspace, &self.cwd).await
                && workspace["archivedAt"].is_null()
                && parent["archivedAt"].is_null()
                && parent["workspaceId"] == self.workspace
                && parent["cwd"] == self.cwd,
            "Mission directory changed"
        );
        ensure!(!app.cancel.is_cancelled(), "Daemon shutting down");
        let created = app.agents.create(&self.actor, json!({
            "type":"agent.create.request", "agentId":launch.agent_id, "workspaceId":self.workspace,
            "config":launch.config, "initialPrompt":launch.prompt,
            "labels":{(LABEL):launch.agent_id, "paseo.parent-agent-id":self.parent},
        })).await?;
        let snapshot = &created["liveSnapshot"];
        let turn = text(snapshot, "activeTurnId").or_else(|| text(snapshot, "lastTurnId"));
        let outcome = if created["initialPromptStarted"] == true {
            Outcome::Working
        } else {
            Outcome::NotStarted
        };
        Ok((outcome, turn.map(str::to_owned)))
    }

    async fn dispatch(&self, app: &AppState, path: &Path, launch: &Launch) -> Result<()> {
        let (started, turn) = self
            .launch(app, launch)
            .await
            .unwrap_or((Outcome::NotStarted, None));
        let _gate = lock(path).await;
        let mut board = load(path).await?;
        let index = board.index(launch.id)?;
        let task = &mut board.tasks[index];
        ensure!(
            task.wave.as_ref() == Some(&self.id)
                && task
                    .attempts
                    .last()
                    .is_some_and(|a| a.agent_id == launch.agent_id),
            "Mission reservation changed"
        );
        task.attempts.last_mut().unwrap().turn_id = turn;
        let outcome = match app.agents.agent_snapshot(&launch.agent_id).await? {
            Some(snapshot) if task.owns(&snapshot, &launch.agent_id) => {
                let observed = task.attempts.last_mut().unwrap().observe(&snapshot);
                if observed == Outcome::Interrupted {
                    started
                } else {
                    observed
                }
            }
            Some(_) => Outcome::Replaced,
            None if started == Outcome::Working => Outcome::Interrupted,
            None => started,
        };
        task.record(outcome);
        save(path, &mut board).await
    }

    async fn drive(self, app: Arc<AppState>, path: PathBuf) -> Result<()> {
        while !app.cancel.is_cancelled() {
            let launches = {
                let _gate = lock(&path).await;
                let mut board = load(&path).await?;
                let changed = board.reconcile(&app.agents).await?;
                let launches = board.reserve(&self.id);
                if changed || !launches.is_empty() {
                    save(&path, &mut board).await?;
                }
                if !board
                    .tasks
                    .iter()
                    .any(|t| t.wave.as_ref() == Some(&self.id))
                {
                    return Ok(());
                }
                launches
            };
            if launches.is_empty() {
                tokio::select! {
                    _ = app.cancel.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            }
            // A storage error for one card must not drop a sibling's in-flight create.
            let results = futures_util::future::join_all(
                launches
                    .iter()
                    .map(|launch| self.dispatch(&app, &path, launch)),
            )
            .await;
            for result in results {
                result?;
            }
        }
        Ok(())
    }
}

async fn models(app: &AppState, provider: &str, cwd: &str) -> Result<Vec<String>> {
    let entry = app.providers.entry(provider)?;
    ensure!(
        entry.enabled && matches!(entry.spec.family.as_str(), "omp" | "codex" | "claude"),
        "Unsupported mission provider"
    );
    let catalog = app
        .providers
        .catalog(provider, Some(Path::new(cwd)), true)
        .await
        .map_err(|_| anyhow::anyhow!("Provider catalog unavailable"))?;
    ensure!(catalog["status"] == "ready", "Provider catalog unavailable");
    let models = catalog["models"]
        .as_array()
        .context("No model catalog")?
        .iter()
        .filter(|m| m["isSelectable"] != false)
        .filter_map(|m| text(m, "id").filter(|id| valid_name(id, 256)))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    ensure!(models.len() <= 4096, "Model catalog too large");
    Ok(models)
}

fn edit_paths(page: &Value) -> BTreeSet<&str> {
    let mut paths = BTreeSet::new();
    for row in page["rows"].as_array().into_iter().flatten() {
        let item = &row["item"];
        if item["type"] != "tool_call" || item["status"] != "completed" {
            continue;
        }
        let detail = &item["detail"];
        let paths_in_call = text(detail, "filePath").into_iter().chain(
            item["metadata"]["additionalEditPaths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        );
        if matches!(
            text(detail, "type"),
            Some("edit" | "write" | "file_edit" | "file_write")
        ) {
            paths.extend(paths_in_call.filter(|path| valid_name(path, 1024)).take(32));
        }
        if matches!(text(item, "name"), Some("apply_patch" | "fileChange")) {
            paths.extend(
                item["input"]["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|file| text(file, "path").filter(|p| valid_name(p, 1024)))
                    .take(32),
            );
        }
    }
    paths
}

fn task_id(value: &Value) -> Result<u32> {
    Ok(u32::try_from(value.as_u64().context("Missing card ID")?)?)
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let app = manager.app()?;
    let action = required(input, "action")?;
    let cwd = required(agent, "cwd")?;
    let workspace_id = required(agent, "workspaceId")?;
    let project = required(workspace, "projectId")?;
    if action == "models" {
        return Ok(json!({"models":models(&app, required(input,"provider")?, cwd).await?}));
    }
    let path = file(&app.home, project);
    let _gate = lock(&path).await;
    let mut board = load(&path).await?;
    if board.reconcile(manager).await? {
        save(&path, &mut board).await?;
    }
    if action == "get" {
        if input["revision"] == board.revision {
            let running: Vec<_> = board
                .tasks
                .iter()
                .filter(|task| task.lane == Lane::Running)
                .map(|task| json!({"id":task.id,"attempt":task.attempts.last()}))
                .collect();
            return Ok(json!({"unchanged":true,"now":timestamp(),"running":running}));
        }
        return board.view(&app);
    }
    ensure!(
        input["revision"] == board.revision,
        "Mission board changed. Refresh before applying changes."
    );
    let selected = if input["id"].is_null() {
        None
    } else {
        let index = board.index(task_id(&input["id"])?)?;
        ensure!(
            board.tasks[index].belongs(workspace_id, cwd),
            "Open a session in the card's directory"
        );
        Some(index)
    };
    let index = || selected.context("Select a mission card");
    let mut wave = None;
    match action {
        "settings" => {
            let goal = required(input, "goal")?.trim();
            ensure!(
                goal == board.goal || !board.tasks.iter().any(Task::locked),
                "Wait for active workers before changing the goal"
            );
            board.goal = goal.to_owned();
            board.limit = usize::try_from(input["limit"].as_u64().context("Invalid concurrency")?)?;
            ensure!(
                board.limit
                    >= board
                        .tasks
                        .iter()
                        .filter(|t| t.lane == Lane::Running)
                        .count(),
                "More workers are active than the new limit"
            );
        }
        "save" => {
            let spec: Spec = serde_json::from_value(input["spec"].clone())?;
            spec.validate()?;
            if let Some(index) = selected {
                let task = &mut board.tasks[index];
                ensure!(
                    !task.locked() && matches!(task.lane, Lane::Backlog | Lane::Blocked),
                    "Move this card to backlog before editing"
                );
                task.spec = spec;
            } else {
                ensure!(
                    board.tasks.len() < MAX_TASKS,
                    "Remove a card before adding more"
                );
                board.tasks.push(Task {
                    id: board.next_id,
                    workspace_id: workspace_id.to_owned(),
                    cwd: cwd.to_owned(),
                    spec,
                    lane: Lane::Backlog,
                    wave: None,
                    tries: 0,
                    attempts: Vec::new(),
                });
                board.next_id = board
                    .next_id
                    .checked_add(1)
                    .context("Mission ID exhausted")?;
            }
        }
        "move" => board.move_to(index()?, serde_json::from_value(input["lane"].clone())?)?,
        "remove" => {
            let index = index()?;
            ensure!(!board.tasks[index].locked(), "Cancel this worker first");
            board.tasks.remove(index);
        }
        "start" | "startAll" | "approveNext" => {
            app.projects.assert_automation_allowed(workspace_id).await?;
            let batch = Wave {
                id: Uuid::new_v4().to_string(),
                parent: required(agent, "id")?.to_owned(),
                project: project.to_owned(),
                workspace: workspace_id.to_owned(),
                cwd: cwd.to_owned(),
                actor: context.principal().clone(),
            };
            match action {
                "approveNext" => {
                    let index = index()?;
                    board.move_to(index, Lane::Done)?;
                    board.enqueue(&batch, None, Some(board.tasks[index].id))?;
                }
                "start" => board.enqueue(&batch, Some(index()?), None)?,
                _ => {
                    ensure!(selected.is_none(), "Start all does not accept a card ID");
                    board.enqueue(&batch, None, None)?;
                }
            }
            LIVE.lock().unwrap().insert(batch.id.clone());
            wave = Some(batch);
        }
        "cancel" | "files" => {
            let task = &mut board.tasks[index()?];
            if action == "cancel" && task.lane == Lane::Backlog && task.wave.is_some() {
                task.wave = None;
            } else {
                let attempt = task.attempts.last().context("No worker for this card")?;
                let id = &attempt.agent_id;
                manager.authorize(context.principal(), id).await?;
                let snapshot = manager
                    .agent_snapshot(id)
                    .await?
                    .context("Mission worker missing")?;
                ensure!(task.owns(&snapshot, id), "Worker identity changed");
                if action == "files" {
                    let page = manager
                        .observe_timeline(id, &json!({"direction":"tail","limit":96}))
                        .await?;
                    let paths = edit_paths(&page);
                    return Ok(
                        json!({"paths":paths.iter().take(32).collect::<Vec<_>>(),"partial":paths.len()>32 || page["hasOlder"]==true}),
                    );
                }
                ensure!(
                    task.lane == Lane::Running && attempt.outcome == Outcome::Working,
                    "Worker is not ready for cancellation"
                );
                let turn = attempt
                    .turn_id
                    .as_deref()
                    .context("Worker has not reported a turn yet")?;
                ensure!(
                    input["expectedTurnId"] == turn && input["workerId"] == *id,
                    "Worker changed; refresh and check the current turn"
                );
                manager
                    .control(
                        context.principal(),
                        id,
                        "cancel",
                        json!({"expectedTurnId":turn}),
                    )
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "Unable to confirm stop; check the worker before trying again"
                        )
                    })?;
                board.reconcile(manager).await?;
            }
        }
        _ => bail!("Unknown mission action"),
    }
    save(&path, &mut board).await?;
    if let Some(wave) = wave {
        let state = app.clone();
        tokio::spawn(async move {
            if let Err(error) = wave.drive(state, path).await {
                tracing::warn!(%error, "Mission wave stopped");
            }
        });
    }
    board.view(&app)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(id: u32, path: &str, depends: &[u32]) -> Task {
        Task {
            id,
            workspace_id: "workspace".into(),
            cwd: "/work".into(),
            spec: Spec {
                title: format!("Task {id}"),
                brief: String::new(),
                provider: "omp".into(),
                model: "test/model".into(),
                scopes: vec![path.into()],
                depends: depends.to_vec(),
            },
            lane: Lane::Backlog,
            wave: None,
            tries: 0,
            attempts: vec![],
        }
    }

    fn wave() -> Wave {
        Wave {
            id: Uuid::new_v4().to_string(),
            parent: "parent".into(),
            project: "project".into(),
            workspace: "workspace".into(),
            cwd: "/work".into(),
            actor: json!({"kind":"owner"}),
        }
    }

    #[test]
    fn rejects_indirect_cycles_missing_dependencies_and_escaping_scopes() {
        let mut board = Board {
            tasks: vec![
                card(1, "src", &[3]),
                card(2, "tests", &[1]),
                card(3, ".", &[2]),
            ],
            next_id: 4,
            ..Board::default()
        };
        assert!(board.validate().is_err());
        board.tasks[0].spec.depends = vec![4];
        assert!(board.validate().is_err());
        board.tasks[0].spec.depends.clear();
        assert!(board.validate().is_ok());
        for path in [
            "../src",
            "src/../tests",
            "src//tmp",
            "/abs",
            "C:\\src",
            "**",
        ] {
            board.tasks[0].spec.scopes = vec![path.to_owned()];
            assert!(board.validate().is_err(), "{path}");
        }
    }

    #[test]
    fn parallel_waves_respect_ownership_slots_and_review_boundaries() -> Result<()> {
        let mut board = Board {
            tasks: vec![
                card(1, "src", &[]),
                card(2, "SRC/main.rs", &[]),
                card(3, "src2", &[]),
                card(4, "docs", &[1]),
                card(5, "lib", &[]),
            ],
            next_id: 6,
            limit: 2,
            ..Board::default()
        };
        let batch = wave();
        board.enqueue(&batch, None, None)?;
        let started = board.reserve(&batch.id);
        assert_eq!(started.iter().map(|l| l.id).collect::<Vec<_>>(), vec![1, 3]);
        assert!(board.reserve(&batch.id).is_empty());
        assert!(!board.tasks[3].locked());
        board.tasks[2].record(Outcome::Failed);
        assert_eq!(board.reserve(&batch.id)[0].id, 5);
        board.tasks[0].record(Outcome::Completed);
        assert_eq!(board.tasks[0].lane, Lane::Review);
        assert!(!board.ready(3));
        assert_eq!(board.reserve(&batch.id)[0].id, 2);
        board.move_to(0, Lane::Done)?;
        let next = wave();
        board.enqueue(&next, None, Some(1))?;
        assert!(board.reserve(&next.id).is_empty());
        board.tasks[1].record(Outcome::Completed);
        assert_eq!(board.reserve(&next.id)[0].id, 4);
        assert_eq!(board.tasks[2].lane, Lane::Blocked);
        let retry = wave();
        board.enqueue(&retry, Some(2), None)?;
        board.tasks[4].record(Outcome::Completed);
        let retried = board.reserve(&retry.id);
        assert_eq!(retried[0].id, 3);
        assert_ne!(retried[0].agent_id, started[1].agent_id);
        assert_eq!(board.tasks[2].attempts[0].outcome, Outcome::Failed);
        assert_eq!(board.tasks[0].tries, 1);
        Ok(())
    }

    #[test]
    fn permission_wait_holds_worker_and_new_turn_is_not_adopted() {
        let mut attempt = Attempt::new(&card(1, "src", &[]).spec);
        let waiting = json!({"activeTurnId":"first","pendingPermissions":[{"id":"approve"}],
            "lastUsage":{"inputTokens":42,"totalCostUsd":0.07}});
        assert_eq!(attempt.observe(&waiting), Outcome::Working);
        assert_eq!(attempt.approvals, 1);
        assert_eq!(attempt.cost, Some(0.07));
        let replacement =
            json!({"activeTurnId":"second","lifecycle":"running","lastUsage":{"inputTokens":999}});
        assert_eq!(attempt.observe(&replacement), Outcome::Replaced);
        assert_eq!(attempt.turn_id.as_deref(), Some("first"));
        assert_eq!(attempt.input_tokens, Some(42.0));
    }

    #[tokio::test]
    async fn recovery_reconciles_reservations_without_resending_or_starting_queued_tasks()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let storage = storage::AgentStorage::new(app.home.clone());
        storage.initialize().await?;
        app.agents
            .storage
            .set(storage)
            .map_err(|_| anyhow::anyhow!("Storage already initialized"))?;
        let mut board = Board {
            tasks: vec![
                card(1, "a", &[]),
                card(2, "b", &[]),
                card(3, "c", &[]),
                card(4, "d", &[]),
            ],
            next_id: 5,
            limit: 3,
            ..Board::default()
        };
        let batch = wave();
        board.enqueue(&batch, None, None)?;
        let launches = board.reserve(&batch.id);
        let path = file(&app.home, &batch.project);
        save(&path, &mut board).await?;
        for (index, status) in ["idle", "running"].iter().enumerate() {
            let id = &launches[index].agent_id;
            app.agents
                .storage()?
                .upsert(json!({
                    "id":id, "provider":"omp", "workspaceId":"workspace", "cwd":"/work",
                    "labels":{(LABEL):id}, "createdAt":"2026-01-01T00:00:00Z",
                    "updatedAt":"2026-01-01T00:00:00Z", "lastStatus":status,
                    "lastTurnOutcome":"turn_completed"
                }))
                .await?;
        }
        drop(batch);
        recover(&app).await?;
        recover(&app).await?;
        let recovered = load(&path).await?;
        assert_eq!(recovered.tasks[0].lane, Lane::Review);
        assert_eq!(recovered.tasks[1].lane, Lane::Blocked);
        assert_eq!(recovered.tasks[2].attempts[0].outcome, Outcome::Interrupted);
        assert_eq!(recovered.tasks[3].lane, Lane::Backlog);
        assert_eq!(recovered.tasks[3].tries, 0);
        assert!(recovered.tasks.iter().all(|t| !t.locked()));
        assert_eq!(app.agents.storage()?.list().await?.len(), 2);
        Ok(())
    }

    #[test]
    fn file_projection_excludes_failed_tools_contents_and_commands() {
        let page = json!({"rows":[
            {"item":{"type":"tool_call","status":"completed","detail":{"type":"edit","filePath":"a","content":"private"},
                "metadata":{"additionalEditPaths":["b"]}}},
            {"item":{"type":"tool_call","status":"failed","detail":{"type":"write","filePath":"c"}}},
            {"item":{"type":"tool_call","status":"completed","detail":{"type":"shell","command":"touch d"}}},
            {"item":{"type":"tool_call","status":"completed","name":"apply_patch","input":{"files":[{"path":"e","diff":"private"}]}}}
        ]});
        assert_eq!(edit_paths(&page), BTreeSet::from(["a", "b", "e"]));
    }
}
