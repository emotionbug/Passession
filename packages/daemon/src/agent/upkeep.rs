//! The normal scheduler sends prompts to agents with checkout tools. Maintenance
//! uses its cadence math, but reserves an independent, read-only review instead.
use super::{AgentManager, profiles, required, storage};
use crate::{
    automation, providers::registry::ProviderEntry, state::AppState, transport::RequestContext,
};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod evidence;
mod review;
#[cfg(test)]
mod tests;

const LIMIT: usize = 256 * 1024;
const CONFLICT: &str = "This run changed; refresh before continuing";
const MODEL: &str = "Selected model is unavailable; refresh the catalog";
static LOCKS: LazyLock<storage::KeyLocks> = LazyLock::new(storage::KeyLocks::default);
static ACTIVE: LazyLock<Mutex<HashMap<String, CancellationToken>>> = LazyLock::new(Mutex::default);

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    provider: String,
    model: String,
    days: u32,
    files: Vec<String>,
    packages: Vec<String>,
    constraints: String,
}

impl Settings {
    fn validate(&self) -> Result<()> {
        ensure!(
            matches!(self.days, 1 | 7 | 14 | 30),
            "Invalid maintenance interval"
        );
        ensure!(
            !self.provider.is_empty()
                && self.provider.len() <= 128
                && !self.model.is_empty()
                && self.model.len() <= 512
                && !self.model.starts_with('-')
                && !self
                    .model
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace()),
            "{MODEL}"
        );
        ensure!(
            self.constraints.len() <= 2048 && evidence::safe(&self.constraints),
            "Invalid or sensitive maintenance constraints"
        );
        evidence::validate(&self.files, &self.packages)
    }

    fn next(&self) -> Result<i64> {
        let every = i64::from(self.days) * 86_400_000;
        Ok(
            automation::next_run_at(&json!({"type":"every", "everyMs":every}), Utc::now())?
                .timestamp_millis(),
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Plan {
    settings: Settings,
    workspace: String,
    cwd: String,
    root: evidence::Root,
    provider_pin: String,
}

fn provider_pin(entry: &ProviderEntry) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(
        &entry.identity,
    )?)))
}

impl Plan {
    async fn check(&self, app: &AppState, project: &str) -> Result<Arc<ProviderEntry>> {
        self.settings.validate()?;
        app.projects
            .assert_automation_allowed(&self.workspace)
            .await?;
        let workspace = app
            .projects
            .workspace(&self.workspace)
            .await?
            .context("Session directory no longer exists")?;
        ensure!(
            workspace["archivedAt"].is_null()
                && workspace["projectId"] == project
                && super::desk::in_directory(&workspace, &self.cwd).await
                && app
                    .projects
                    .project(project)
                    .await?
                    .is_some_and(|p| p["archivedAt"].is_null())
                && evidence::Root::resolve(&self.cwd).await? == self.root,
            "Session or directory changed"
        );
        let provider = app.providers.entry(&self.settings.provider)?;
        ensure!(
            review::supported(&provider) && provider_pin(&provider)? == self.provider_pin,
            "{MODEL}"
        );
        if provider.spec.family == "omp"
            && let Some(policy) = profiles::active(&app.home, project).await?
        {
            ensure!(
                policy.files.is_empty()
                    || self.settings.files.iter().all(|p| policy.files.contains(p)),
                "Maintenance files exceed the active OMP profile"
            );
        }
        Ok(provider)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
enum Status {
    Running,
    Stopping,
    Completed,
    Interrupted,
    Canceled,
    Changed,
    Evidence,
    Provider,
    Invalid,
    Timeout,
}

#[derive(Serialize, Deserialize)]
struct Run {
    id: String,
    started: i64,
    finished: Option<i64>,
    scheduled: bool,
    status: Status,
}

impl Run {
    fn active(&self) -> bool {
        matches!(self.status, Status::Running | Status::Stopping)
    }
    fn finish(&mut self, status: Status) {
        self.status = status;
        self.finished = Some(Utc::now().timestamp_millis());
    }
}

#[derive(Serialize, Deserialize)]
struct Report {
    run: String,
    at: i64,
    sources: Vec<evidence::Source>,
    versions: Vec<evidence::Version>,
    findings: Vec<review::Finding>,
}

#[derive(Serialize, Deserialize)]
struct Schedule {
    project: String,
    revision: String,
    plan: Plan,
    next: Option<i64>,
    last: Option<Run>,
    report: Option<Report>,
}

impl Schedule {
    fn busy(&self) -> bool {
        self.last.as_ref().is_some_and(Run::active)
    }

    fn reserve(&mut self, scheduled: bool, now: i64) -> Result<String> {
        ensure!(
            !self.busy() && (!scheduled || self.next.is_some_and(|n| n <= now)),
            "{CONFLICT}"
        );
        // Coalesce missed slots. Even a crash immediately after the reservation
        // must not replay this slot. Run Now also resets an enabled interval.
        if self.next.is_some() {
            self.next = Some(self.plan.settings.next()?);
        }
        let id = Uuid::new_v4().to_string();
        self.last = Some(Run {
            id: id.clone(),
            started: now,
            finished: None,
            scheduled,
            status: Status::Running,
        });
        Ok(id)
    }

    fn recover(&mut self) -> bool {
        let Some(run) = self.last.as_mut().filter(|r| r.active()) else {
            return false;
        };
        if ACTIVE.lock().unwrap().contains_key(&run.id) {
            return false;
        }
        run.finish(Status::Interrupted);
        self.next = None;
        true
    }

    async fn save(&mut self, path: &Path) -> Result<()> {
        self.revision = Uuid::new_v4().to_string();
        let bytes = serde_json::to_vec(self)?;
        ensure!(bytes.len() <= LIMIT, "Maintenance report is too large");
        storage::atomic_bytes(path, &bytes).await
    }
}

fn file(home: &Path, project: &str) -> PathBuf {
    home.join("upkeep")
        .join(format!("{}.json", hex::encode(Sha256::digest(project))))
}

async fn load(home: &Path, path: &Path) -> Result<Option<Schedule>> {
    let input = match tokio::fs::File::open(path).await {
        Ok(input) => input,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut bytes = Vec::new();
    input.take(LIMIT as u64 + 1).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() <= LIMIT, "Invalid maintenance record");
    let mut state: Schedule =
        serde_json::from_slice(&bytes).context("Invalid maintenance record")?;
    ensure!(
        file(home, &state.project) == path,
        "Maintenance project mismatch"
    );
    if state.recover() {
        state.save(path).await?;
    }
    Ok(Some(state))
}

struct Lease(String);
impl Drop for Lease {
    fn drop(&mut self) {
        ACTIVE.lock().unwrap().remove(&self.0);
    }
}

async fn begin(
    app: &Arc<AppState>,
    path: &Path,
    schedule: &mut Schedule,
    scheduled: bool,
) -> Result<()> {
    ensure!(!app.cancel.is_cancelled(), "Daemon shutting down");
    let id = schedule.reserve(scheduled, Utc::now().timestamp_millis())?;
    let stop = app.cancel.child_token();
    {
        let mut active = ACTIVE.lock().unwrap();
        ensure!(active.len() < 4, "Too many active maintenance reviews");
        active.insert(id.clone(), stop.clone());
    }
    let lease = Lease(id);
    schedule.save(path).await?;
    let app = app.clone();
    let path = path.to_owned();
    let project = schedule.project.clone();
    let plan = schedule.plan.clone();
    let previous = schedule
        .report
        .as_ref()
        .map(|r| r.sources.clone())
        .unwrap_or_default();
    tokio::spawn(async move {
        let result = tokio::select! {
            biased;
            _ = stop.cancelled() => Err(Status::Canceled),
            result = tokio::time::timeout(Duration::from_secs(300), review::run(&app, &project, &plan, &lease.0, previous, &stop)) => result.unwrap_or(Err(Status::Timeout)),
        };
        let _lane = LOCKS.lock(&path.to_string_lossy()).await;
        let saved = async {
            let Some(mut state) = load(&app.home, &path).await? else {
                return Ok(());
            };
            let Some(run) = state
                .last
                .as_mut()
                .filter(|r| r.id == lease.0 && r.active())
            else {
                return Ok(());
            };
            if stop.is_cancelled() || run.status == Status::Stopping {
                run.finish(if app.cancel.is_cancelled() {
                    Status::Interrupted
                } else {
                    Status::Canceled
                });
            } else {
                match result {
                    Ok(report) => {
                        state.report = Some(report);
                        run.finish(Status::Completed);
                    }
                    Err(status) => {
                        run.finish(status);
                        if status == Status::Changed {
                            state.next = None;
                        }
                    }
                }
            }
            state.save(&path).await
        }
        .await;
        drop(lease);
        if saved.is_err() {
            tracing::error!("Unable to checkpoint maintenance review");
        }
    });
    Ok(())
}

pub(crate) fn start(app: &Arc<AppState>) {
    let weak = Arc::downgrade(app);
    let cancel = app.cancel.clone();
    tokio::spawn(async move {
        loop {
            let Some(app) = weak.upgrade() else { return };
            if scan(&app).await.is_err() {
                tracing::warn!("Cannot enumerate maintenance schedules");
            }
            drop(app);
            tokio::select! { _ = cancel.cancelled() => return, _ = tokio::time::sleep(Duration::from_secs(60)) => {} }
        }
    });
}

async fn scan(app: &Arc<AppState>) -> Result<()> {
    let mut dir = match tokio::fs::read_dir(app.home.join("upkeep")).await {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    while let Some(entry) = dir.next_entry().await? {
        if app.cancel.is_cancelled() {
            break;
        }
        let path = entry.path();
        if !path.extension().is_some_and(|s| s == "json") || !entry.file_type().await?.is_file() {
            continue;
        }
        let _lane = LOCKS.lock(&path.to_string_lossy()).await;
        match load(&app.home, &path).await {
            Ok(Some(mut state))
                if !state.busy()
                    && state
                        .next
                        .is_some_and(|n| n <= Utc::now().timestamp_millis()) =>
            {
                if begin(app, &path, &mut state, true).await.is_err() {
                    tracing::warn!("Could not reserve scheduled maintenance");
                }
            }
            Err(_) => tracing::warn!("Ignoring unreadable maintenance schedule"),
            _ => (),
        }
    }
    Ok(())
}

fn view(app: &AppState, project: &str, state: Option<&Schedule>) -> Value {
    let entries = app.providers.entries();
    let providers: Vec<_> = entries
        .iter()
        .filter(|e| review::supported(e))
        .map(|e| &e.spec.id)
        .collect();
    json!({"projectId": project, "providers":providers, "revision":state.map(|s| &s.revision),
        "workspaceId":state.map(|s| &s.plan.workspace), "cwd":state.map(|s| &s.plan.cwd),
        "settings":state.map(|s| &s.plan.settings), "next":state.and_then(|s| s.next),
        "last":state.and_then(|s| s.last.as_ref()), "report":state.and_then(|s| s.report.as_ref())})
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let app = manager.app()?;
    let project = required(workspace, "projectId")?;
    let workspace_id = required(agent, "workspaceId")?;
    let cwd = required(agent, "cwd")?;
    let path = file(&app.home, project);
    let action = required(input, "action")?;
    let _lane = LOCKS.lock(&path.to_string_lossy()).await;
    let mut existing = load(&app.home, &path).await?;
    let recheck = || async {
        let request = json!({"agentId":agent["id"], "workspaceId":workspace_id, "cwd":cwd});
        let (current, directory) = super::desk::resolve(manager, context, &request).await?;
        ensure!(
            directory["projectId"] == project
                && directory["cwd"] == workspace["cwd"]
                && current["createdAt"] == agent["createdAt"]
                && current["provider"] == agent["provider"],
            "Session or directory changed"
        );
        ensure!(
            context.is_live()
                && !context.is_routed()
                && !context.is_host_channel()
                && context.allows("workspace.read")
                && context.allows("workspace.write")
                && context.allows("automation.manage"),
            "Session tool not permitted"
        );
        Ok::<_, anyhow::Error>(())
    };
    recheck().await?;
    if action == "get" {
        return Ok(view(&app, project, existing.as_ref()));
    }
    ensure!(
        context.is_live()
            && input["projectId"] == project
            && input.get("revision") == Some(&json!(existing.as_ref().map(|s| &s.revision))),
        "{CONFLICT}"
    );
    if action == "save" {
        ensure!(
            !existing.as_ref().is_some_and(Schedule::busy) && input["confirmed"] == true,
            "{CONFLICT}"
        );
        let settings: Settings = serde_json::from_value(input["settings"].clone())
            .context("Invalid maintenance settings")?;
        settings.validate()?;
        let enabled = input["enabled"]
            .as_bool()
            .context("Choose whether to schedule maintenance")?;
        let entry = app.providers.entry(&settings.provider)?;
        let plan = Plan {
            settings,
            workspace: workspace_id.into(),
            cwd: cwd.into(),
            root: evidence::Root::resolve(cwd).await?,
            provider_pin: provider_pin(&entry)?,
        };
        plan.check(&app, project).await?;
        let catalog = tokio::time::timeout(
            Duration::from_secs(30),
            app.providers.catalog(&plan.settings.provider, None, true),
        )
        .await
        .context(MODEL)??;
        ensure!(
            catalog["enabled"] != false
                && catalog["status"] == "ready"
                && catalog["models"].as_array().is_some_and(|models| models
                    .iter()
                    .any(|m| m["isSelectable"] != false && m["id"] == plan.settings.model)),
            "{MODEL}"
        );
        plan.check(&app, project).await?;
        recheck().await?;
        let next = enabled.then(|| plan.settings.next()).transpose()?;
        let mut state = Schedule {
            project: project.into(),
            revision: String::new(),
            plan,
            next,
            last: None,
            report: None,
        };
        state.save(&path).await?;
        return Ok(view(&app, project, Some(&state)));
    }
    let state = existing.as_mut().context(CONFLICT)?;
    let here = state.plan.workspace == workspace_id && state.plan.cwd == cwd;
    match action {
        "pause" | "cancel" => {
            ensure!(input["confirmed"] == true, "Confirm maintenance stop");
            if action == "pause" {
                state.next = None;
            } else {
                ensure!(state.busy(), "{CONFLICT}");
            }
            if let Some(run) = state.last.as_mut().filter(|r| r.active()) {
                run.status = Status::Stopping;
                if let Some(token) = ACTIVE.lock().unwrap().get(&run.id) {
                    token.cancel();
                }
            }
            state.save(&path).await?;
        }
        "run" | "resume" => {
            ensure!(
                here && input["confirmed"] == true && !state.busy(),
                "{CONFLICT}"
            );
            state.plan.check(&app, project).await?;
            recheck().await?;
            if action == "resume" {
                ensure!(state.next.is_none(), "{CONFLICT}");
                state.next = Some(state.plan.settings.next()?);
                state.save(&path).await?;
            } else {
                begin(&app, &path, state, false).await?;
            }
        }
        "draft" => {
            let report = state.report.as_ref().context(CONFLICT)?;
            ensure!(
                here && !state.busy() && input["run"] == report.run,
                "{CONFLICT}"
            );
            state.plan.check(&app, project).await?;
            let sources = evidence::read(&state.plan, vec![]).await?;
            ensure!(
                sources
                    .iter()
                    .map(|s| &s.source.digest)
                    .eq(report.sources.iter().map(|s| &s.digest)),
                "Maintenance evidence changed; run again"
            );
            recheck().await?;
        }
        "forget" => {
            ensure!(
                input["confirmed"] == true && !state.busy() && state.next.is_none(),
                "{CONFLICT}"
            );
            tokio::fs::remove_file(&path).await?;
            storage::sync_directory(path.parent().context(CONFLICT)?).await?;
            return Ok(view(&app, project, None));
        }
        _ => bail!("Unknown maintenance action"),
    }
    Ok(view(&app, project, Some(state)))
}
