//! Project mission cards. A queued wave owns only the ready cards the user selected;
//! accepting a review never authorizes another wave unless explicitly requested.
use super::{AgentManager, is_busy, profiles, required, storage, teams, text};
use crate::{state::AppState, transport::RequestContext};
use anyhow::{Context, Result, bail, ensure};
use psess_protocol::agent_team::Role;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

pub(super) mod expansion;
mod planning;
pub(super) mod recovery;
pub(super) mod simulation;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_id: Option<String>,
    // Older attempts were created with an inline prompt and have no send receipt.
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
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
    // Recovery enumerates boards by digest and cannot derive the project ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capture_project: Option<String>,
    #[serde(default)]
    capture_unavailable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expansion: Option<expansion::Record>,
}

fn public_attempt(attempt: &mut Value) {
    if let Some(extra) = attempt.get_mut("expansion").and_then(Value::as_object_mut) {
        extra.retain(|key, _| key == "status");
    }
}

impl Attempt {
    fn new(spec: &Spec) -> Self {
        Self {
            agent_id: Uuid::new_v4().to_string(),
            message_id: Some(Uuid::new_v4().to_string()),
            parent_id: None,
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
            capture_project: None,
            capture_unavailable: false,
            expansion: None,
        }
    }

    fn observe(&mut self, snapshot: &Value) -> Outcome {
        let turn = text(snapshot, "activeTurnId").or_else(|| text(snapshot, "lastTurnId"));
        if let Some(expected) = self.turn_id.as_deref() {
            if turn.is_some_and(|id| id != expected) {
                return Outcome::Replaced;
            }
            if turn.is_none() && !is_busy(snapshot) {
                return Outcome::Interrupted;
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

fn check_profile(files: &[String], profile: Option<&profiles::Profile>) -> Result<()> {
    if !files.is_empty()
        && let Some(profile) = profile
    {
        ensure!(
            profile.role != profiles::Mode::Review,
            "Disable Review before assigning OMP edits"
        );
        ensure!(
            profile.files.is_empty() || files.iter().all(|file| profile.files.contains(file)),
            "Choose files within the active OMP profile"
        );
    }
    Ok(())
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

    // Board storage also supports advisory directory scopes for other providers.
    // Check the stricter OMP contract at edit and admission, not when reading old boards.
    async fn check_omp_files(&self, cwd: &str) -> Result<()> {
        check_files(cwd, &self.scopes).await.with_context(||format!(
            "{}: OMP requires unique, exact relative file names, not . or folders. Leave blank for read-only.",
            self.title
        ))
    }

    fn worker(&self) -> profiles::Worker {
        profiles::Worker {
            role: if self.scopes.is_empty() {
                Role::Review
            } else {
                Role::Implement
            },
            files: self.scopes.clone(),
        }
    }
}

pub(super) async fn check_omp_scope(
    home: &Path,
    project: &str,
    cwd: &str,
    files: &[String],
) -> Result<()> {
    check_files(cwd, files).await?;
    check_profile(files, profiles::active(home, project).await?.as_ref())
}

async fn check_files(cwd: &str, files: &[String]) -> Result<()> {
    profiles::validate_files(files)?;
    for file in files {
        let mut path = PathBuf::from(cwd);
        let mut parts = file.split('/').peekable();
        while let Some(part) = parts.next() {
            path.push(part);
            let metadata = match tokio::fs::symlink_metadata(&path).await {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            };
            let valid = if parts.peek().is_some() {
                metadata.is_dir()
            } else {
                metadata.is_file()
            };
            #[cfg(unix)]
            if metadata.is_file() {
                use std::os::unix::fs::MetadataExt;
                ensure!(metadata.nlink() == 1, "OMP cannot edit hard links: {file}");
            }
            ensure!(
                valid,
                "OMP requires exact file names without symlinks. Replace the folder or link in {file}."
            );
        }
    }
    Ok(())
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
    #[serde(default)]
    held: bool,
    #[serde(default)]
    paused: bool,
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

    async fn check_previous(&self, manager: &AgentManager, current: Option<&str>) -> Result<()> {
        for attempt in &self.attempts {
            if Some(attempt.agent_id.as_str()) == current {
                continue;
            }
            if let Some(agent) = manager.agent_snapshot(&attempt.agent_id).await? {
                ensure!(
                    !is_busy(&agent)
                        && agent["pendingPermissions"]
                            .as_array()
                            .is_none_or(Vec::is_empty),
                    "A previous worker for card #{} is active. Check it before retrying.",
                    self.id
                );
            }
        }
        Ok(())
    }

    async fn observe(&mut self, manager: &AgentManager, missing: Outcome) -> Result<Outcome> {
        let attempt = self.attempts.last().context("Missing worker record")?;
        let Some(snapshot) = manager.agent_snapshot(&attempt.agent_id).await? else {
            return Ok(missing);
        };
        if !self.owns(&snapshot, &attempt.agent_id) {
            return Ok(Outcome::Replaced);
        }
        let attempt = self.attempts.last_mut().unwrap();
        // A crash can land between provider admission and the board write. Only the
        // exact receipt can attribute a subsequent turn to this reservation.
        if attempt.turn_id.is_none()
            && let Some(message) = &attempt.message_id
        {
            let receipt = manager.receipts()?.get(&attempt.agent_id, message).await?;
            let correlation = &receipt["correlation"];
            if correlation["delivery"] != "start" || !correlation["turnId"].is_string() {
                if receipt["dismissed"] == true {
                    return Ok(Outcome::Canceled);
                }
                if snapshot["activeTurnId"].is_string() || snapshot["lastTurnId"].is_string() {
                    return Ok(Outcome::Replaced);
                }
                return Ok(missing);
            }
            attempt.turn_id = text(correlation, "turnId").map(str::to_owned);
        }
        Ok(attempt.observe(&snapshot))
    }

    fn dequeue(&mut self) {
        self.wave = None;
        self.paused = false;
    }

    async fn finish_capture(&mut self, app: &AppState) {
        if self.lane != Lane::Running
            && let Some(attempt) = self.attempts.last_mut()
            && let Some(project) = attempt.capture_project.take()
            && let Err(error) = super::changes::finish(&app.home, &project, &attempt.agent_id).await
        {
            attempt.capture_unavailable = true;
            tracing::warn!(%error, card = self.id, "Could not finalize mission changes");
        }
        expansion::finish(app, self).await;
    }

    async fn cancel(&mut self, manager: &AgentManager, actor: &Value, input: &Value) -> Result<()> {
        if self.lane == Lane::Backlog && self.wave.is_some() {
            self.dequeue();
            return Ok(());
        }
        let attempt = self.attempts.last().context("No worker for this card")?;
        let id = &attempt.agent_id;
        ensure!(
            self.lane == Lane::Running
                && input["workerId"] == *id
                && input
                    .get("expectedTurnId")
                    .is_some_and(|expected| match &attempt.turn_id {
                        Some(turn) => expected == turn,
                        None => expected.is_null(),
                    }),
            "Worker changed; refresh and check the current turn"
        );
        let target = match attempt.outcome {
            Outcome::Starting => {
                let message = attempt
                    .message_id
                    .as_deref()
                    .context("Missing worker send ID")?;
                // Dismissal and provider admission share the durable receipt lock.
                // If dispatch won, stop only the turn that this send actually started.
                let receipt = manager.receipts()?.dismiss(id, message).await?;
                if matches!(
                    text(&receipt, "phase"),
                    Some("missing" | "preparing" | "not_delivered")
                ) {
                    self.record(Outcome::Canceled);
                    return Ok(());
                }
                json!({"expectedMessageId":message})
            }
            Outcome::Working => {
                let turn = attempt.turn_id.as_deref().context("Worker turn unknown")?;
                json!({"expectedTurnId":turn})
            }
            _ => bail!("Worker is not running"),
        };
        let snapshot = manager
            .agent_snapshot(id)
            .await?
            .context("Mission worker missing")?;
        ensure!(self.owns(&snapshot, id), "Worker identity changed");
        let parent = attempt
            .parent_id
            .as_deref()
            .context("Check this legacy worker in its session before stopping")?;
        ensure!(
            manager
                .stop_managed_turn(actor, id, parent, &target)
                .await
                .context("Unable to confirm stop; check the worker before trying again")?,
            "The worker changed or was taken over. Check the session before stopping."
        );
        let outcome = self.observe(manager, Outcome::Interrupted).await?;
        self.record(outcome);
        Ok(())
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
            && self.spec.scopes.iter().any(|left| {
                other
                    .spec
                    .scopes
                    .iter()
                    .any(|right| overlap((&self.cwd, left), (&other.cwd, right)))
            })
    }
}

// A project can contain both a root workspace and a nested directory. Compare
// through the end of the shorter path: owning a folder also owns its contents.
pub(super) fn overlap((a, left): (&str, &str), (b, right): (&str, &str)) -> bool {
    fn parts<'a>(cwd: &'a str, file: &'a str) -> impl Iterator<Item = &'a str> {
        cwd.split(['/', '\\'])
            .chain(file.split('/'))
            .filter(|part| !matches!(*part, "" | "."))
    }
    let (a, b) = if a == b { ("", "") } else { (a, b) };
    parts(a, left)
        .zip(parts(b, right))
        .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Board {
    revision: String,
    goal: String,
    limit: usize,
    next_id: u32,
    tasks: Vec<Task>,
    #[serde(default)]
    final_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    recovery: Vec<recovery::Checkpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired: Vec<Task>,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            revision: String::new(),
            goal: String::new(),
            limit: 2,
            next_id: 1,
            tasks: Vec::new(),
            final_checks: Vec::new(),
            recovery: Vec::new(),
            retired: Vec::new(),
        }
    }
}

impl Board {
    fn append(&mut self, workspace: &str, cwd: &str, spec: Spec) -> Result<u32> {
        ensure!(
            self.tasks.len() < MAX_TASKS,
            "Remove a card before adding more"
        );
        let id = self.next_id;
        self.next_id = id.checked_add(1).context("Mission ID exhausted")?;
        self.tasks.push(Task {
            id,
            workspace_id: workspace.to_owned(),
            cwd: cwd.to_owned(),
            spec,
            lane: Lane::Backlog,
            wave: None,
            tries: 0,
            attempts: Vec::new(),
            held: false,
            paused: false,
        });
        Ok(id)
    }

    fn edit(&mut self, index: usize, spec: Spec) -> Result<()> {
        let task = &mut self.tasks[index];
        ensure!(
            matches!(task.lane, Lane::Backlog | Lane::Blocked),
            "Move this card to backlog before editing"
        );
        // The old wave owns only the original spec. Never reuse its prepared policy.
        task.dequeue();
        task.spec = spec;
        Ok(())
    }

    fn reorder(&mut self, index: usize, earlier: bool) -> Result<()> {
        let task = &self.tasks[index];
        ensure!(task.lane == Lane::Backlog, "Reorder pending cards only");
        let local = |other: &Task| {
            other.lane == Lane::Backlog && other.belongs(&task.workspace_id, &task.cwd)
        };
        let other = if earlier {
            self.tasks[..index].iter().rposition(local)
        } else {
            self.tasks[index + 1..]
                .iter()
                .position(local)
                .map(|i| i + index + 1)
        }
        .context("No adjacent pending card")?;
        self.tasks.swap(index, other);
        Ok(())
    }

    fn targets(
        &self,
        workspace: &str,
        cwd: &str,
        action: &str,
        input: &Value,
    ) -> Result<Vec<usize>> {
        let rows = input["targets"]
            .as_array()
            .context("Confirm the current workers first")?;
        let indices: Vec<_> = self
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, task)| {
                task.belongs(workspace, cwd)
                    && task.locked()
                    && (action == "cancelAll"
                        || (task.lane == Lane::Backlog && task.paused == (action == "resume")))
            })
            .map(|(i, _)| i)
            .collect();
        ensure!(
            !indices.is_empty() && indices.len() == rows.len(),
            "Mission queue changed"
        );
        for (&i, row) in indices.iter().zip(rows) {
            let task = &self.tasks[i];
            let active = task.attempts.last().filter(|_| task.lane == Lane::Running);
            ensure!(
                row["id"] == task.id
                    && row.get("wave") == Some(&json!(task.wave))
                    && row.get("workerId") == Some(&json!(active.map(|a| &a.agent_id)))
                    && row.get("expectedTurnId")
                        == Some(&json!(active.and_then(|a| a.turn_id.as_ref()))),
                "Worker changed; refresh and check the current turn"
            );
        }
        Ok(indices)
    }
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
        ensure!(
            self.final_checks.len() <= 16 && self.final_checks.iter().all(|c| valid_name(c, 512)),
            "Enter up to 16 final checks of 512 bytes each"
        );
        let mut ids = HashSet::new();
        for task in &self.tasks {
            ensure!(
                task.id < self.next_id && ids.insert(task.id),
                "Invalid mission card ID"
            );
            task.spec.validate()?;
            ensure!(
                (!task.paused || (task.wave.is_some() && task.lane == Lane::Backlog))
                    && (!task.held || (task.wave.is_none() && task.lane == Lane::Backlog)),
                "Invalid pending card state"
            );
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
        ensure!(!task.held, "Release this card first");
        let previous = std::mem::replace(&mut task.lane, lane);
        if let Err(error) = self.validate() {
            self.tasks[index].lane = previous;
            return Err(error);
        }
        Ok(())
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
                && !task.held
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

    fn reserve(&mut self, wave: &Wave) -> Vec<Launch> {
        let mut slots = self.limit.min(wave.limit).saturating_sub(
            self.tasks
                .iter()
                .filter(|t| t.lane == Lane::Running)
                .count(),
        );
        let mut omp_slots = wave.omp_slots;
        let mut launches = Vec::new();
        for i in 0..self.tasks.len() {
            if slots == 0 {
                break;
            }
            let task = &self.tasks[i];
            if task.wave.as_ref() != Some(&wave.id)
                || task.lane != Lane::Backlog
                || task.paused
                || !self.ready(i)
                || self
                    .tasks
                    .iter()
                    .any(|other| other.lane == Lane::Running && task.conflicts(other))
            {
                continue;
            }
            if let Some(worker) = wave.workers.get(&task.id) {
                if omp_slots == 0
                    || (!worker.files.is_empty()
                        && wave.occupied.iter().any(|(cwd, owner)| {
                            teams::overlaps_at(&task.cwd, &worker.files, cwd, owner)
                        }))
                {
                    continue;
                }
                omp_slots -= 1;
            }
            let task = &mut self.tasks[i];
            let mut attempt = Attempt::new(&task.spec);
            attempt.parent_id = Some(wave.parent.clone());
            if wave
                .workers
                .get(&task.id)
                .is_some_and(|w| !w.files.is_empty())
            {
                attempt.capture_project = Some(wave.project.clone());
            }
            let scope = if task.spec.scopes.is_empty() {
                "Read only. Do not edit files.".to_owned()
            } else if wave.workers.contains_key(&task.id) {
                format!(
                    "Only edit these exact files: {}",
                    task.spec.scopes.join(", ")
                )
            } else {
                format!(
                    "Only edit these relative paths or their descendants: {}",
                    task.spec.scopes.join(", ")
                )
            };
            let mut prompt = format!(
                "Work only on the following mission card in the current directory. Do not commit, push, publish, deploy or delegate. If anything requires action outside the declared scope, stop and report it. Report changes, checks and blockers for human review.\n{scope}\n\nGoal: {}\nTask: {}\n{}",
                self.goal, task.spec.title, task.spec.brief
            );
            if wave.workers.contains_key(&task.id) {
                expansion::instruct(&mut prompt, task, &self.goal, &mut attempt);
            }
            launches.push(Launch {
                id: task.id,
                agent_id: attempt.agent_id.clone(),
                message_id: attempt.message_id.clone().unwrap(),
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

    fn reservation(&self, wave: &Wave, launch: &Launch) -> Option<usize> {
        self.tasks.iter().position(|task| {
            task.id == launch.id
                && task.wave.as_ref() == Some(&wave.id)
                && task.lane == Lane::Running
                && task.attempts.last().is_some_and(|run| {
                    run.agent_id == launch.agent_id && run.outcome == Outcome::Starting
                })
        })
    }

    async fn reconcile(&mut self, manager: &AgentManager) -> Result<bool> {
        self.observe_running(manager, true).await
    }

    async fn observe_running(&mut self, manager: &AgentManager, finalize: bool) -> Result<bool> {
        let mut changed = false;
        for task in &mut self.tasks {
            if !task.locked() {
                continue;
            }
            let live = task
                .wave
                .as_ref()
                .is_some_and(|id| LIVE.lock().unwrap().contains(id));
            if !live && task.wave.is_some() {
                task.dequeue();
                changed = true;
            }
            if task.lane != Lane::Running {
                continue;
            }
            let attempt = task.attempts.last().context("Missing worker record")?;
            if live && attempt.outcome == Outcome::Starting {
                continue;
            }
            let unbound = attempt.turn_id.is_none();
            let previous = attempt.outcome;
            let outcome = task.observe(manager, Outcome::Interrupted).await?;
            changed |=
                outcome != previous || (unbound && task.attempts.last().unwrap().turn_id.is_some());
            task.record(outcome);
            if finalize && task.lane != Lane::Running {
                task.finish_capture(manager.app()?.as_ref()).await;
            }
        }
        Ok(changed)
    }

    fn session_view(&self, app: &AppState, agent: &Value) -> Result<Value> {
        let mut data = self.view(app)?;
        data["sessionProvider"] = agent["provider"].clone();
        data["retired"] = self
            .retired
            .iter()
            .filter(|t| agent["workspaceId"] == t.workspace_id && agent["cwd"] == t.cwd)
            .map(|t| json!({"id":t.id,"spec":{"title":t.spec.title},"tries":t.tries}))
            .collect::<Vec<_>>()
            .into();
        data["lastUserMessageAt"] = agent["lastUserMessageAt"].clone();
        data["sessionModel"] =
            json!(text(&agent["runtimeInfo"], "model").or_else(|| text(&agent["config"], "model")));
        Ok(data)
    }

    fn view(&self, app: &AppState) -> Result<Value> {
        let mut data = json!({
            "revision":self.revision,"goal":self.goal,"limit":self.limit,
            "nextId":self.next_id,"tasks":self.tasks,"finalChecks":self.final_checks,
        });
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
        data["planners"] = json!(
            entries
                .iter()
                .filter(|entry| entry.enabled
                    && entry.spec.family == "omp"
                    && teams::native_supported(&entry.spec))
                .map(|entry| &entry.spec.id)
                .collect::<Vec<_>>()
        );
        for (i, task) in self.tasks.iter().enumerate() {
            let row = &mut data["tasks"][i];
            for attempt in row["attempts"].as_array_mut().into_iter().flatten() {
                public_attempt(attempt);
            }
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
    message_id: String,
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
    workers: HashMap<u32, profiles::Worker>,
    limit: usize,
    omp_slots: usize,
    occupied: Vec<(String, profiles::Worker)>,
}

impl Drop for Wave {
    fn drop(&mut self) {
        LIVE.lock().unwrap().remove(&self.id);
    }
}

async fn project_limit(home: &Path, project: &str, omp: bool) -> Result<u8> {
    let project_max = super::rules::load(home, project).await?.max_parallel;
    let team_max = if omp {
        teams::max_concurrent(home, project).await?
    } else {
        0
    };
    Ok([project_max, team_max]
        .into_iter()
        .filter(|n| *n != 0)
        .min()
        .unwrap_or(u8::MAX))
}

impl Wave {
    fn new(context: &RequestContext, agent: &Value, project: &str) -> Result<Self> {
        Ok(Self {
            id: Uuid::new_v4().to_string(),
            parent: required(agent, "id")?.to_owned(),
            project: project.to_owned(),
            workspace: required(agent, "workspaceId")?.to_owned(),
            cwd: required(agent, "cwd")?.to_owned(),
            actor: context.principal().clone(),
            workers: HashMap::new(),
            limit: usize::from(u8::MAX),
            omp_slots: MAX_PARALLEL,
            occupied: Vec::new(),
        })
    }

    async fn rule_limit(&self, app: &AppState) -> Result<u8> {
        project_limit(&app.home, &self.project, !self.workers.is_empty()).await
    }

    async fn prepare(&mut self, app: &AppState, board: &Board) -> Result<()> {
        for task in board
            .tasks
            .iter()
            .filter(|task| task.wave.as_ref() == Some(&self.id))
        {
            task.check_previous(&app.agents, None).await?;
            let provider = app.providers.entry(&task.spec.provider)?;
            expansion::check_provider(task, provider.spec.family.as_str())?;
            ensure!(
                provider.enabled
                    && matches!(provider.spec.family.as_str(), "omp" | "codex" | "claude"),
                "Choose an enabled OMP, Codex or Claude mission provider"
            );
            if provider.spec.family == "omp" {
                ensure!(
                    teams::native_supported(&provider.spec),
                    "OMP mission workers require a provider with extension support"
                );
                task.spec.check_omp_files(&task.cwd).await?;
                self.workers.insert(task.id, task.spec.worker());
            }
        }
        if !self.workers.is_empty()
            && let Some(profile) = profiles::active(&app.home, &self.project).await?
        {
            for worker in self.workers.values() {
                check_profile(&worker.files, Some(&profile))?;
            }
            if profile.concurrency != 0 {
                self.limit = usize::from(profile.concurrency);
            }
        }
        Ok(())
    }

    async fn launch(
        &self,
        app: &AppState,
        path: &Path,
        launch: &Launch,
    ) -> Result<(Outcome, Option<String>)> {
        let provider = required(&launch.config, "provider")?;
        super::verification::ensure_launch_allowed(&app.agents, &self.project)?;
        let catalog = models(app, provider, &self.cwd).await?;
        if !catalog.iter().any(|m| launch.config["model"] == *m) {
            return Ok((Outcome::Unavailable, None));
        }
        let worker = self.workers.get(&launch.id);
        let _team = if worker.is_some() {
            Some(app.agents.team_locks.lock(&self.project).await)
        } else {
            None
        };
        let entry = app.providers.entry(provider)?;
        ensure!(
            entry.enabled
                && (entry.spec.family == "omp") == worker.is_some()
                && (worker.is_none() || teams::native_supported(&entry.spec)),
            "Mission provider changed"
        );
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
        {
            let board = load(path).await?;
            let Some(index) = board.reservation(self, launch) else {
                return Ok((Outcome::Canceled, None));
            };
            let task = &board.tasks[index];
            task.check_previous(&app.agents, Some(&launch.agent_id))
                .await?;
            if worker.is_some() {
                task.spec.check_omp_files(&self.cwd).await?;
            }
        }
        let id = &launch.agent_id;
        let mut labels = json!({(LABEL):id, "paseo.parent-agent-id":self.parent});
        if let Some(worker) = worker {
            let profile = profiles::active(&app.home, &self.project).await?;
            check_profile(&worker.files, profile.as_ref())?;
            let limit = profile.as_ref().map_or(0, |profile| profile.concurrency);
            teams::check_capacity(
                &app.agents,
                &self.project,
                &self.workspace,
                &self.cwd,
                worker.role,
                &worker.files,
                self.rule_limit(app)
                    .await?
                    .min(if limit == 0 { u8::MAX } else { limit }),
            )
            .await?;
            ensure!(
                app.agents.agent_snapshot(id).await?.is_none(),
                "Worker ID already used"
            );
            worker.save(&app.home, &self.project, id).await?;
            labels[teams::PROJECT_LABEL] = json!(self.project);
            labels["passession.team-role"] = json!(worker.role.id());
        }
        // The internal command retains an explicit subdirectory. Public creation
        // with a workspace ID always resets cwd to that workspace's root.
        let created = if app.cancel.is_cancelled() {
            Err(anyhow::anyhow!("Daemon shutting down"))
        } else {
            app.agents.create(&self.actor, json!({
                "kind":"mcp", "agentId":id, "workspaceId":self.workspace,
                "provider":provider, "cwd":self.cwd, "config":launch.config, "labels":labels,
            })).await
        };
        if worker.is_some() && created.is_err() {
            profiles::Worker::discard_failed(&app.agents, &self.project, id).await?;
        }
        let created = created?;
        let snapshot = &created["liveSnapshot"];
        ensure!(
            snapshot["id"] == *id
                && snapshot["labels"][LABEL] == *id
                && snapshot["workspaceId"] == self.workspace
                && snapshot["cwd"] == self.cwd
                && snapshot["provider"] == provider,
            "Mission worker identity changed"
        );
        {
            // Serialize the capture boundary against cancellation/reconciliation. After
            // this point the send receipt fences cancellation even during provider I/O.
            let _gate = lock(path).await;
            let mut board = load(path).await?;
            let Some(index) = board.reservation(self, launch) else {
                return Ok((Outcome::Canceled, None));
            };
            super::verification::ensure_launch_allowed(&app.agents, &self.project)?;
            if let Some(worker) = worker.filter(|w| !w.files.is_empty()) {
                check_omp_scope(&app.home, &self.project, &self.cwd, &worker.files).await?;
                // Unsupported Git captures are not permission failures. The exact
                // file policy still applies, and the attempt must not promise undo.
                if let Err(error) =
                    super::changes::begin(&app.home, &self.project, &self.cwd, id, &worker.files)
                        .await
                {
                    tracing::warn!(%error, card=launch.id, "Mission change tracking unavailable");
                    board.tasks[index]
                        .attempts
                        .last_mut()
                        .unwrap()
                        .capture_unavailable = true;
                    save(path, &mut board).await?;
                }
            }
        }
        ensure!(!app.cancel.is_cancelled(), "Daemon shutting down");
        let sent = app
            .agents
            .send_immediate(
                &self.actor,
                id,
                json!({
                    "prompt":launch.prompt, "initialPrompt":true, "requireIdle":true,
                    "unarchive":false, "clientMessageId":launch.message_id,
                }),
            )
            .await?;
        Ok((
            Outcome::Working,
            Some(required(&sent, "turnId")?.to_owned()),
        ))
    }

    async fn dispatch(&self, app: &AppState, path: &Path, launch: &Launch) -> Result<()> {
        let (started, turn) = match self.launch(app, path, launch).await {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(%error, card = launch.id, "Mission worker launch failed");
                (Outcome::NotStarted, None)
            }
        };
        let _gate = lock(path).await;
        let mut board = load(path).await?;
        let Some(index) = board.reservation(self, launch) else {
            // Cancellation may have won while the provider was opening. A late
            // acknowledgement must not restore it or end the rest of this wave.
            return Ok(());
        };
        let task = &mut board.tasks[index];
        task.attempts.last_mut().unwrap().turn_id = turn;
        let missing = if started == Outcome::Working {
            Outcome::Interrupted
        } else {
            started
        };
        let outcome = task.observe(&app.agents, missing).await?;
        task.record(outcome);
        task.finish_capture(app).await;
        save(path, &mut board).await
    }

    // The board counts reservations before the provider sends its first event.
    // Linked team workers consume managed slots too, but not board slots.
    async fn refresh_capacity(
        &mut self,
        app: &AppState,
        board: &Board,
        profile_limit: usize,
    ) -> Result<()> {
        let rules = usize::from(self.rule_limit(app).await?);
        self.limit = rules.min(profile_limit);
        if self.workers.is_empty() {
            return Ok(());
        }
        let active: HashSet<_> = board
            .tasks
            .iter()
            .filter(|t| t.lane == Lane::Running)
            .filter_map(|t| t.attempts.last())
            .filter(|a| {
                app.providers
                    .entry(&a.provider)
                    .is_ok_and(|p| p.spec.family == "omp")
            })
            .map(|a| a.agent_id.as_str())
            .collect();
        let mut slots = rules.min(profile_limit).saturating_sub(active.len());
        self.occupied.clear();
        let check_files = self.workers.values().any(|w| !w.files.is_empty());
        for (id, cwd) in teams::busy_workers(&app.agents, &self.project).await? {
            if active.contains(id.as_str()) {
                continue;
            }
            slots = slots.saturating_sub(1);
            if slots == 0 {
                break;
            }
            if check_files
                && let Some(owner) = teams::worker_scope(&app.agents, &self.project, &id).await?
            {
                self.occupied.push((cwd, owner));
            }
        }
        self.omp_slots = slots;
        Ok(())
    }

    async fn drive(mut self, app: Arc<AppState>, path: PathBuf) -> Result<()> {
        let profile_limit = self.limit;
        while !app.cancel.is_cancelled() {
            let launches = {
                let _gate = lock(&path).await;
                let mut board = load(&path).await?;
                let changed = board.reconcile(&app.agents).await?;
                let launches =
                    if board.tasks.iter().any(|task| {
                        task.wave.as_ref() == Some(&self.id)
                            && task.lane == Lane::Backlog
                            && !task.paused
                    }) && super::verification::ensure_launch_allowed(&app.agents, &self.project)
                        .is_ok()
                    {
                        self.refresh_capacity(&app, &board, profile_limit).await?;
                        board.reserve(&self)
                    } else {
                        Vec::new()
                    };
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

async fn reconciled(manager: &AgentManager, path: &Path) -> Result<Board> {
    let mut board = load(path).await?;
    if board.reconcile(manager).await? {
        save(path, &mut board).await?;
    }
    Ok(board)
}

/// Observational tools must not finish captures or mutate a board while reading it.
pub(super) async fn snapshot(manager: &AgentManager, project: &str) -> Result<Value> {
    let app = manager.app()?;
    load(&file(&app.home, project)).await?.view(&app)
}

pub(super) async fn current(manager: &AgentManager, project: &str) -> Result<Value> {
    let app = manager.app()?;
    let path = file(&app.home, project);
    let _gate = lock(&path).await;
    reconciled(manager, &path).await?.view(&app)
}

pub(super) async fn add_draft(
    manager: &AgentManager,
    agent: &Value,
    workspace: &Value,
    title: &str,
    brief: &str,
    provider: &str,
    model: &str,
) -> Result<u32> {
    let app = manager.app()?;
    let project = required(workspace, "projectId")?;
    let cwd = required(agent, "cwd")?;
    let workspace_id = required(agent, "workspaceId")?;
    let spec = Spec {
        title: title.trim().to_owned(),
        brief: brief.trim().to_owned(),
        provider: provider.to_owned(),
        model: model.to_owned(),
        scopes: Vec::new(),
        depends: Vec::new(),
    };
    spec.validate()?;
    ensure!(
        models(&app, provider, cwd)
            .await?
            .iter()
            .any(|m| m == model),
        "Choose an available worker model"
    );
    let entry = app.providers.entry(provider)?;
    ensure!(
        entry.spec.family != "omp" || teams::native_supported(&entry.spec),
        "OMP workers require extension support"
    );
    planning::check_source(&app, agent, project).await?;
    let path = file(&app.home, project);
    let _gate = lock(&path).await;
    let mut board = reconciled(manager, &path).await?;
    let id = board.append(workspace_id, cwd, spec)?;
    save(&path, &mut board).await?;
    Ok(id)
}

// The caller holds the board lock. A failed preparation must leave no runnable
// reservations behind. In particular, never widen a targeted retry to startAll.
async fn queue_selected(
    app: &Arc<AppState>,
    context: &RequestContext,
    agent: &Value,
    project: &str,
    path: &Path,
    board: &mut Board,
    ids: &[u32],
) -> Result<()> {
    ensure!(!ids.is_empty(), "Select a mission card");
    let mut batch = Wave::new(context, agent, project)?;
    for &id in ids {
        board.enqueue(&batch, Some(board.index(id)?), None)?;
    }
    launch_wave(app, context, agent, path, board, &mut batch).await?;
    drive(app, path, batch);
    Ok(())
}

async fn launch_wave(
    app: &AppState,
    context: &RequestContext,
    agent: &Value,
    path: &Path,
    board: &mut Board,
    batch: &mut Wave,
) -> Result<()> {
    ensure!(
        !board
            .tasks
            .iter()
            .any(|t| t.belongs(&batch.workspace, &batch.cwd) && t.paused),
        "Resume the paused queue first"
    );
    batch.prepare(app, board).await?;
    planning::check_source(app, agent, &batch.project).await?;
    app.projects
        .assert_automation_allowed(&batch.workspace)
        .await?;
    super::verification::ensure_launch_allowed(&app.agents, &batch.project)?;
    ensure!(
        context.is_live()
            && context.allows("workspace.write")
            && context.allows("automation.manage"),
        "Mission operation canceled"
    );
    LIVE.lock().unwrap().insert(batch.id.clone());
    save(path, board).await
}

fn drive(app: &Arc<AppState>, path: &Path, wave: Wave) {
    let state = app.clone();
    let path = path.to_owned();
    tokio::spawn(async move {
        if let Err(error) = wave.drive(state, path).await {
            tracing::warn!(%error, "Mission wave stopped");
        }
    });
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
    if matches!(action, "plan" | "replan" | "stopPlan") {
        return planning::execute(app, context, agent, workspace, input).await;
    }
    // Model catalogs can involve provider I/O. Keep this outside the queue lock.
    let draft = if matches!(action, "appendPlan" | "applyRevision") {
        Some(planning::Draft::parse(&app, agent, project, input).await?)
    } else {
        None
    };
    let path = file(&app.home, project);
    let _gate = lock(&path).await;
    let mut board = reconciled(manager, &path).await?;
    ensure!(
        context.is_live()
            && context.allows("workspace.write")
            && context.allows("automation.manage"),
        "Mission operation canceled"
    );
    if action == "get" {
        if input["revision"] == board.revision {
            let running: Vec<_> = board
                .tasks
                .iter()
                .filter(|task| task.lane == Lane::Running)
                .map(|task| {
                    let mut row = json!({"id":task.id,"attempt":task.attempts.last()});
                    public_attempt(&mut row["attempt"]);
                    row
                })
                .collect();
            return Ok(json!({"unchanged":true,"now":timestamp(),"running":running}));
        }
        return board.session_view(&app, agent);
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
    match action {
        "appendPlan" | "applyRevision" => {
            let draft = draft.context("Missing plan")?;
            super::desk::reauthorize(manager, context, agent, workspace).await?;
            draft.confirm_source(&app, agent, project).await?;
            if action == "applyRevision" {
                draft
                    .revise(&app, context, agent, &path, &mut board)
                    .await?;
            } else {
                draft.append(&mut board, workspace_id, cwd)?;
            }
        }
        "returnToBoard" => {
            let id = task_id(&input["retiredId"])?;
            let pos = board
                .retired
                .iter()
                .position(|t| t.id == id && t.belongs(workspace_id, cwd))
                .context("Mission card not found")?;
            let mut task = board.retired.remove(pos);
            task.lane = Lane::Backlog;
            task.held = true;
            task.spec.depends.retain(|dep| board.index(*dep).is_ok());
            board.tasks.push(task);
        }
        "hold" | "release" => {
            let task = &mut board.tasks[index()?];
            ensure!(
                task.lane == Lane::Backlog && task.held == (action == "release"),
                "Select a pending card"
            );
            task.dequeue();
            task.held = action == "hold";
        }
        "earlier" | "later" => board.reorder(index()?, action == "earlier")?,
        "pause" | "resume" | "cancelAll" => {
            let targets = board.targets(workspace_id, cwd, action, input)?;
            if action == "resume" {
                app.projects.assert_automation_allowed(workspace_id).await?;
                super::verification::ensure_launch_allowed(manager, project)?;
            }
            let mut failed = false;
            for (&i, row) in targets.iter().zip(input["targets"].as_array().unwrap()) {
                let task = &mut board.tasks[i];
                if action == "cancelAll" {
                    if let Err(error) = task.cancel(manager, context.principal(), row).await {
                        tracing::warn!(%error, card = task.id, "Mission stop not confirmed");
                        failed = true;
                    }
                } else {
                    task.paused = action == "pause";
                }
            }
            if action == "cancelAll" {
                // Stop every confirmed turn before spending time on Git snapshots.
                for i in targets {
                    board.tasks[i].finish_capture(&app).await;
                }
            }
            if failed {
                save(&path, &mut board).await?;
                bail!(
                    "Some worker stops could not be confirmed. Refresh and inspect active workers."
                );
            }
        }
        "settings" => {
            let goal = required(input, "goal")?.trim();
            ensure!(
                goal == board.goal || !board.tasks.iter().any(Task::locked),
                "Wait for active workers before changing the goal"
            );
            board.goal = goal.to_owned();
            if let Some(checks) = input.get("finalChecks") {
                board.final_checks = serde_json::from_value(checks.clone())?;
            }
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
            if app.providers.entry(&spec.provider)?.spec.family == "omp" {
                spec.check_omp_files(cwd).await?;
            }
            if let Some(index) = selected {
                board.edit(index, spec)?;
            } else {
                board.append(workspace_id, cwd, spec)?;
            }
        }
        "move" => board.move_to(index()?, serde_json::from_value(input["lane"].clone())?)?,
        "remove" => {
            let index = index()?;
            ensure!(!board.tasks[index].locked(), "Cancel this worker first");
            board.tasks.remove(index);
        }
        "start" | "startAll" | "approveNext" => {
            let mut batch = Wave::new(context, agent, project)?;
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
            launch_wave(&app, context, agent, &path, &mut board, &mut batch).await?;
            drive(&app, &path, batch);
            return board.session_view(&app, agent);
        }
        "cancel" => {
            board.tasks[index()?]
                .cancel(manager, context.principal(), input)
                .await?;
            board.tasks[index()?].finish_capture(&app).await;
        }
        "files" => {
            let task = &board.tasks[index()?];
            let attempt = task.attempts.last().context("No worker for this card")?;
            let id = &attempt.agent_id;
            manager.authorize(context.principal(), id).await?;
            let snapshot = manager
                .agent_snapshot(id)
                .await?
                .context("Mission worker missing")?;
            ensure!(task.owns(&snapshot, id), "Worker identity changed");
            let page = manager
                .observe_timeline(id, &json!({"direction":"tail","limit":96}))
                .await?;
            let paths = edit_paths(&page);
            return Ok(
                json!({"paths":paths.iter().take(32).collect::<Vec<_>>(),"partial":paths.len()>32 || page["hasOlder"]==true}),
            );
        }
        _ => bail!("Unknown mission action"),
    }
    save(&path, &mut board).await?;
    board.session_view(&app, agent)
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
            held: false,
            paused: false,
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
            workers: HashMap::new(),
            limit: MAX_PARALLEL,
            omp_slots: MAX_PARALLEL,
            occupied: Vec::new(),
        }
    }

    #[test]
    fn a_busy_linked_worker_defers_only_its_files_and_managed_slots() -> Result<()> {
        let mut board = Board {
            tasks: vec![
                card(1, "src/a", &[]),
                card(2, "src/b", &[]),
                card(3, "src/c", &[]),
                card(4, "docs", &[]),
            ],
            limit: 4,
            next_id: 5,
            ..Board::default()
        };
        board.tasks[3].spec.provider = "codex".into();
        let mut batch = wave();
        batch.workers = board.tasks[..3]
            .iter()
            .map(|t| (t.id, t.spec.worker()))
            .collect();
        batch.omp_slots = 1;
        batch
            .occupied
            .push(("/work/src".into(), card(5, "a", &[]).spec.worker()));
        board.enqueue(&batch, None, None)?;
        let first = board.reserve(&batch);
        assert_eq!(first.iter().map(|l| l.id).collect::<Vec<_>>(), [2, 4]);
        assert!(board.tasks[0].attempts.is_empty() && board.tasks[2].attempts.is_empty());
        batch.occupied.clear();
        assert_eq!(board.reserve(&batch)[0].id, 1);
        Ok(())
    }

    #[test]
    fn paused_and_edited_queue_preserves_live_attempt_and_drops_stale_policy() -> Result<()> {
        let mut board = Board {
            tasks: vec![card(1, "a", &[]), card(2, "b", &[]), card(3, "c", &[])],
            next_id: 4,
            limit: 1,
            ..Board::default()
        };
        let batch = wave();
        board.enqueue(&batch, None, None)?;
        let launched = board.reserve(&batch);
        board.tasks[1].paused = true;
        board.tasks[2].paused = true;
        assert!(board.edit(0, card(9, "other", &[]).spec).is_err());
        board.reorder(2, true)?;
        assert!(board.reservation(&batch, &launched[0]).is_some());
        board.edit(2, card(2, "new", &[1]).spec)?;
        assert!(!board.tasks[2].locked());
        board.tasks[0].record(Outcome::Completed);
        assert!(board.reserve(&batch).is_empty());
        board.tasks[1].paused = false;
        assert_eq!(board.reserve(&batch)[0].id, 3);
        assert!(!board.ready(2));
        board.validate()
    }

    #[test]
    fn batch_stop_fences_wave_turn_and_directory_before_any_cancellation() -> Result<()> {
        let mut board = Board {
            tasks: vec![card(1, "a", &[]), card(2, "b", &[]), card(3, "c", &[])],
            next_id: 4,
            limit: 1,
            ..Board::default()
        };
        board.tasks[2].cwd = "/other".into();
        let batch = wave();
        board.enqueue(&batch, None, None)?;
        let launches = board.reserve(&batch);
        let mut input = json!({"targets":[
            {"id":1, "workerId": launches[0].agent_id, "expectedTurnId":null,"wave":batch.id},
            {"id":2, "workerId":null,"expectedTurnId":null,"wave":batch.id}
        ]});
        let targets = |input: &Value| board.targets("workspace", "/work", "cancelAll", input);
        assert_eq!(targets(&input)?, vec![0, 1]);
        input["targets"][1]["wave"] = json!("other");
        assert!(targets(&input).is_err());
        input["targets"][1]["wave"] = json!(batch.id);
        input["targets"][0]["expectedTurnId"] = json!("replaced");
        assert!(targets(&input).is_err());
        Ok(())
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
        let started = board.reserve(&batch);
        assert_eq!(started.iter().map(|l| l.id).collect::<Vec<_>>(), vec![1, 3]);
        assert!(board.reserve(&batch).is_empty());
        assert!(!board.tasks[3].locked());
        board.tasks[2].record(Outcome::Failed);
        assert_eq!(board.reserve(&batch)[0].id, 5);
        board.tasks[0].record(Outcome::Completed);
        assert_eq!(board.tasks[0].lane, Lane::Review);
        assert!(!board.ready(3));
        assert_eq!(board.reserve(&batch)[0].id, 2);
        board.move_to(0, Lane::Done)?;
        let next = wave();
        board.enqueue(&next, None, Some(1))?;
        assert!(board.reserve(&next).is_empty());
        board.tasks[1].record(Outcome::Completed);
        assert_eq!(board.reserve(&next)[0].id, 4);
        assert_eq!(board.tasks[2].lane, Lane::Blocked);
        let retry = wave();
        board.enqueue(&retry, Some(2), None)?;
        board.tasks[4].record(Outcome::Completed);
        let retried = board.reserve(&retry);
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
        let launches = board.reserve(&batch);
        // Legacy worker creation had no separate message receipt.
        for task in &mut board.tasks {
            if let Some(run) = task.attempts.last_mut() {
                run.message_id = None;
            }
        }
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
    fn dependent_fences_its_predecessors_until_sent_back_to_backlog() -> Result<()> {
        let mut board = Board {
            tasks: vec![card(1, "a", &[]), card(2, "b", &[]), card(3, "c", &[1, 2])],
            next_id: 4,
            ..Board::default()
        };
        let batch = wave();
        board.move_to(0, Lane::Review)?;
        board.move_to(0, Lane::Done)?;
        assert!(board.enqueue(&batch, None, Some(1)).is_err());
        assert!(board.move_to(2, Lane::Review).is_err());
        board.move_to(1, Lane::Review)?;
        board.move_to(1, Lane::Done)?;
        board.enqueue(&batch, None, Some(2))?;
        assert!(board.move_to(0, Lane::Blocked).is_err());
        assert_eq!(board.reserve(&batch)[0].id, 3);
        assert!(board.move_to(1, Lane::Review).is_err());
        board.tasks[2].record(Outcome::Completed);
        assert!(board.move_to(0, Lane::Backlog).is_err());
        board.move_to(2, Lane::Done)?;
        assert!(board.move_to(0, Lane::Backlog).is_err());
        board.move_to(2, Lane::Backlog)?;
        board.move_to(0, Lane::Backlog)?;
        assert!(!board.ready(2));
        Ok(())
    }

    #[test]
    fn nested_workspaces_cannot_reserve_the_same_file_in_parallel() -> Result<()> {
        let mut board = Board {
            tasks: vec![card(1, "src/file.rs", &[]), card(2, "FILE.rs", &[])],
            next_id: 3,
            ..Board::default()
        };
        let root = wave();
        let mut nested = wave();
        nested.cwd = "/work/src".into();
        nested.workspace = "nested".into();
        board.tasks[1].cwd.clone_from(&nested.cwd);
        board.tasks[1].workspace_id.clone_from(&nested.workspace);
        board.enqueue(&root, None, None)?;
        board.enqueue(&nested, None, None)?;
        assert_eq!(board.reserve(&root)[0].id, 1);
        assert!(board.reserve(&nested).is_empty());
        board.tasks[0].record(Outcome::Completed);
        assert_eq!(board.reserve(&nested)[0].id, 2);
        Ok(())
    }

    #[tokio::test]
    async fn orchestrator_workers_bind_exact_files_or_read_only_even_on_resume() -> Result<()> {
        use crate::providers::api::LaunchContext;

        let root = tempfile::tempdir()?;
        let cwd = root.path().to_str().unwrap();
        std::fs::create_dir(root.path().join("src"))?;
        let mut spec = card(1, ".", &[]).spec;
        spec.validate()?;
        assert!(spec.check_omp_files(cwd).await.is_err());
        spec.scopes = vec!["src".into()];
        assert!(spec.check_omp_files(cwd).await.is_err());
        spec.scopes = vec!["src/new".into(), "src/new/file".into()];
        assert!(spec.check_omp_files(cwd).await.is_err());
        spec.scopes = vec!["src/new.rs".into()];
        spec.check_omp_files(cwd).await?;
        let mut context = LaunchContext {
            agent_id: "child".into(),
            home: root.path().join("home"),
            executable: std::env::current_exe()?,
            env: [(teams::PROJECT_CONTEXT.into(), "project".into())].into(),
            mcp_servers: json!({}),
            tool_catalog: json!([]),
            tool_manifest: json!([]),
            tool_executor: None,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let profile = context
            .home
            .join("agent-profiles")
            .join(teams::project_key("project"))
            .join("profiles.json");
        storage::atomic_json(
            &profile,
            &json!({
                "revision":"first", "active":"Lead",
                "profiles":[{"name":"Lead","role":"orchestrator","files":["src/new.rs","other.rs"]}]
            }),
        )
        .await?;
        let active = profiles::active(&context.home, "project").await?;
        assert!(check_profile(&["outside.rs".into()], active.as_ref()).is_err());
        check_profile(&spec.scopes, active.as_ref())?;
        spec.worker()
            .save(&context.home, "project", &context.agent_id)
            .await?;
        for _ in 0..2 {
            profiles::bind(&mut context, "project").await?;
            let policy = profiles::Policy::get(&context)?.unwrap();
            assert_eq!(policy.worker, Some(Role::Implement));
            assert!(!policy.orchestrator() && !policy.read_only() && policy.restricted());
            assert_eq!(policy.profile.files, spec.scopes);
        }
        context.agent_id = "reader".into();
        spec.scopes.clear();
        spec.worker()
            .save(&context.home, "project", &context.agent_id)
            .await?;
        profiles::bind(&mut context, "project").await?;
        let reader = profiles::Policy::get(&context)?.unwrap();
        assert!(reader.read_only() && !reader.orchestrator());
        Ok(())
    }

    #[tokio::test]
    async fn canceled_reservation_fences_late_prompt_and_preserves_other_queued_cards() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let mut board = Board {
            tasks: vec![card(1, "a", &[]), card(2, "b", &[]), card(3, "c", &[])],
            next_id: 4,
            ..Board::default()
        };
        let mut batch = wave();
        batch.limit = 1;
        board.enqueue(&batch, None, None)?;
        let launch = board.reserve(&batch).pop().unwrap();
        let id = &launch.agent_id;
        app.agents
            .receipts
            .get_or_init(|| async {
                super::super::receipts::MessageReceipts::new(app.home.clone())
            })
            .await;
        let stop = json!({"workerId":id, "expectedTurnId":null});
        board.tasks[0]
            .cancel(&app.agents, &batch.actor, &stop)
            .await?;
        board.tasks[1]
            .cancel(&app.agents, &batch.actor, &json!({}))
            .await?;
        assert!(board.reservation(&batch, &launch).is_none());
        assert_eq!(board.tasks[0].attempts[0].outcome, Outcome::Canceled);
        assert_eq!(board.reserve(&batch)[0].id, 3);
        assert_eq!(board.tasks[1].tries, 0);
        let cell = super::super::actions::tests::receipted_cell(&app, id).await;
        let late = json!({"prompt":"do not dispatch", "clientMessageId":launch.message_id});
        assert!(
            app.agents
                .send_immediate(&batch.actor, id, late)
                .await
                .is_err()
        );
        assert_eq!(cell.data.lock().await.snapshot["activeTurnId"], "live-turn");
        Ok(())
    }

    #[tokio::test]
    async fn starting_stop_targets_only_the_receipted_turn_and_recovery_never_adopts_a_replacement()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        // A workspace-bound cancellation publishes attention with the host identity.
        app.config
            .initialize_with_overrides(&json!({"listen":"127.0.0.1:0","relayEnabled":false}))
            .await?;
        app.transport.prepare().await?;
        let mut board = Board {
            tasks: vec![card(1, "a", &[]), card(2, "b", &[]), card(3, "c", &[])],
            next_id: 4,
            limit: 3,
            ..Board::default()
        };
        let batch = wave();
        board.enqueue(&batch, None, None)?;
        let launches = board.reserve(&batch);
        let manager = &app.agents;
        let prompt = "withhold synthetic user message until interrupted";
        for launch in &launches {
            let id = &launch.agent_id;
            let cell = super::super::actions::tests::receipted_cell(&app, id).await;
            {
                let mut data = cell.data.lock().await;
                data.snapshot["cwd"] = json!(batch.cwd);
                data.snapshot["workspaceId"] = json!(batch.workspace);
                data.snapshot["labels"] = json!({(LABEL):id,"paseo.parent-agent-id":batch.parent});
            }
            manager.send_immediate(&batch.actor, id, json!({
                "prompt":prompt, "initialPrompt":true, "clientMessageId":launch.message_id, "activeTurnBehavior":"interrupt"
            })).await?;
        }
        let stop =
            |index: usize| json!({"workerId":launches[index].agent_id,"expectedTurnId":null});
        assert!(
            board.tasks[0]
                .cancel(manager, &batch.actor, &stop(1))
                .await
                .is_err()
        );
        board.tasks[0]
            .cancel(manager, &batch.actor, &stop(0))
            .await?;
        assert_eq!(board.tasks[0].attempts[0].outcome, Outcome::Canceled);
        let id = &launches[1].agent_id;
        let replacement = manager
            .send_immediate(
                &batch.actor,
                id,
                json!({
                    "prompt":prompt, "activeTurnBehavior":"interrupt"
                }),
            )
            .await?;
        assert!(
            board.tasks[1]
                .cancel(manager, &batch.actor, &stop(1))
                .await
                .is_err()
        );
        let path = file(&app.home, &batch.project);
        save(&path, &mut board).await?;
        drop(batch);
        recover(&app).await?;
        let mut recovered = load(&path).await?;
        assert_eq!(recovered.tasks[1].attempts[0].outcome, Outcome::Replaced);
        assert!(
            recovered.tasks[1]
                .check_previous(manager, None)
                .await
                .is_err()
        );
        assert_eq!(
            manager.agent_snapshot(id).await?.unwrap()["activeTurnId"],
            replacement["turnId"]
        );
        let running = &mut recovered.tasks[2];
        let run = &running.attempts[0];
        assert_eq!(run.outcome, Outcome::Working);
        let target = json!({"workerId":run.agent_id,"expectedTurnId":run.turn_id});
        let owner = json!({"kind":"owner"});
        assert!(running.cancel(manager, &owner, &stop(2)).await.is_err());
        running.cancel(manager, &owner, &target).await?;
        assert_eq!(running.attempts[0].outcome, Outcome::Canceled);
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
