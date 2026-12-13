//! Project test explorer. Discovery is passive until the owner reviews a
//! collection command. Desk requests can select known suites and cases, never
//! supply shell source. Only the two internal callers use reviewed shell text.
mod discovery;
mod engine;

use super::{AgentManager, required, storage};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
pub(super) use discovery::{Filter, Focus, Target};
use discovery::{Project, Suite, Test};
use engine::Report;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{fs, io::AsyncReadExt, time::Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_SELECTED: usize = 12;
const MAX_HISTORY: usize = 20;
const MAX_BYTES: usize = 2 << 20;
const CHANGED: &str = "Test selection changed; refresh and review again";
static LOCKS: LazyLock<storage::KeyLocks> = LazyLock::new(storage::KeyLocks::default);
static LIVE: LazyLock<Mutex<HashMap<PathBuf, Active>>> = LazyLock::new(Mutex::default);
static PREVIEWS: Mutex<VecDeque<Preview>> = Mutex::new(VecDeque::new());

/// Only fixed default commands; no script bodies or paths enter a shell.
pub(super) async fn suggest(cwd: &Path) -> Result<Vec<String>> {
    let root = fs::canonicalize(cwd).await?;
    let project = discovery::inspect(&root).await?;
    Ok(project
        .suites
        .iter()
        .filter(|s| !matches!(s, Suite::Npm(key) if key != "test"))
        .map(Suite::command)
        .collect())
}

pub(super) fn validate_commands(commands: &[String]) -> Result<()> {
    ensure!(
        commands.len() <= 16
            && commands
                .iter()
                .all(|s| !s.trim().is_empty() && s.len() <= 4096 && !s.contains('\0')),
        "Invalid check commands"
    );
    Ok(())
}

/// For already reviewed, owner-authorized host commands only. A single wall
/// deadline covers the entire sequence. Cancellation never advances to the next.
pub(super) async fn run_suite(
    cwd: &Path,
    commands: &[String],
    cancel: &CancellationToken,
) -> Result<Value> {
    validate_commands(commands)?;
    let deadline = Instant::now() + engine::LIMIT;
    let mut results = Vec::with_capacity(commands.len());
    for command in commands {
        let row = engine::run(cwd, command.clone(), None, cancel, deadline).await;
        let stop = matches!(row.status.as_str(), "cancelled" | "timedOut");
        results.push(row);
        if stop {
            break;
        }
    }
    let passed = !results.is_empty()
        && results.len() == commands.len()
        && results.iter().all(|r| r.status == "passed")
        && !cancel.is_cancelled();
    Ok(json!({"passed":passed,"cancelled":cancel.is_cancelled(),"results":results}))
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Run {
    id: String,
    scope: String,
    manifest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proof: Option<String>,
    started_at: String,
    status: String,
    tests: Vec<Test>,
    results: Vec<Report>,
}

impl Run {
    fn failed(&self) -> impl Iterator<Item = (&Test, &Report)> {
        self.tests.iter().zip(&self.results).filter(|(_, row)| {
            matches!(
                row.status.as_str(),
                "failed" | "timedOut" | "error" | "empty"
            )
        })
    }

    fn summary(&self) -> Value {
        json!({"id":self.id,"startedAt":self.started_at,"status":self.status,"command":self.tests.first().map(Test::command),"total":self.tests.len(),"failed":self.failed().count(),"passed":self.results.iter().filter(|r| r.status == "passed").count(),"collect":self.tests.first().is_some_and(|t| t.collect)})
    }

    fn retry(&self) -> Result<Vec<Test>> {
        let mut failed = Vec::new();
        for (test, report) in self.failed() {
            let mut next = test.clone();
            // A failing suite with identified cases is narrowed; compile errors,
            // script failures and timeouts retry only the affected invocation.
            if !next.collect && !report.names.is_empty() && !report.partial {
                next.names.clone_from(&report.names);
            }
            failed.push(next);
        }
        ensure!(!failed.is_empty(), "No failures in this run");
        Ok(failed)
    }
}

#[derive(Default, Deserialize, Serialize)]
struct History {
    runs: VecDeque<Run>,
}

impl History {
    async fn load(path: &Path) -> Result<Self> {
        let file = match fs::File::open(path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(bytes.len() <= MAX_BYTES, "Test history too large");
        let mut history: Self = serde_json::from_slice(&bytes)?;
        let live = LIVE.lock().unwrap();
        for run in &mut history.runs {
            if run.status == "running" && live.get(path).is_none_or(|active| active.id != run.id) {
                run.status = "interrupted".into();
            }
        }
        Ok(history)
    }

    async fn save(&mut self, path: &Path) -> Result<()> {
        self.runs.truncate(MAX_HISTORY);
        let mut bytes = b"{\"runs\":[".to_vec();
        for (i, run) in self.runs.iter().enumerate() {
            let previous = bytes.len();
            if i > 0 {
                bytes.push(b',');
            }
            serde_json::to_writer(&mut bytes, run)?;
            if bytes.len() + 2 > MAX_BYTES {
                ensure!(i > 0, "Test run too large");
                bytes.truncate(previous);
                break;
            }
        }
        bytes.extend_from_slice(b"]}");
        storage::atomic_bytes(path, &bytes).await
    }

    fn revision(&self, scope: &str, project: &Project) -> String {
        let mut hash = Sha256::new();
        hash.update(scope);
        hash.update(&project.manifest);
        if let Some(last) = self.runs.front() {
            hash.update(&last.id);
            hash.update(&last.status);
        }
        hex::encode(hash.finalize())
    }

    fn catalogue(&self, scope: &str, project: &Project, suite: &Suite) -> Option<&Report> {
        self.runs
            .iter()
            .find(|run| {
                run.scope == scope
                    && run.manifest == project.manifest
                    && matches!(run.status.as_str(), "passed" | "empty")
                    && run
                        .tests
                        .first()
                        .is_some_and(|test| test.collect && test.suite == *suite)
            })
            .and_then(|run| run.results.first())
    }

    fn find(&self, scope: &str, id: &str) -> Result<&Run> {
        self.runs
            .iter()
            .find(|run| run.scope == scope && run.id == id)
            .context("Test run not found; refresh first")
    }

    fn select(&self, scope: &str, project: &Project, input: &Value) -> Result<Vec<Test>> {
        let suite = |i: usize| project.suites.get(i).context(CHANGED);
        match required(input, "kind")? {
            "collect" => {
                let index = input["index"].as_u64().context(CHANGED)?;
                Ok(vec![Test {
                    suite: suite(index.try_into()?)?.clone(),
                    collect: true,
                    names: vec![],
                }])
            }
            "failed" => {
                let run = self.find(scope, required(input, "runId")?)?;
                ensure!(run.manifest == project.manifest, CHANGED);
                run.retry()
            }
            "selected" => {
                let selected: Vec<(usize, Option<usize>)> =
                    serde_json::from_value(input["selected"].clone())?;
                ensure!(
                    (1..=MAX_SELECTED).contains(&selected.len()),
                    "Select 1–12 tests"
                );
                let mut tests = Vec::with_capacity(selected.len());
                for (i, &(index, case)) in selected.iter().enumerate() {
                    ensure!(
                        !selected[..i].iter().any(|&(other, name)| other == index
                            && (case.is_none() || name.is_none() || case == name)),
                        "Select a suite or individual cases, not both"
                    );
                    let suite = suite(index)?;
                    let names = if let Some(case) = case {
                        vec![
                            self.catalogue(scope, project, suite)
                                .and_then(|r| r.names.get(case))
                                .context(CHANGED)?
                                .clone(),
                        ]
                    } else {
                        vec![]
                    };
                    tests.push(Test {
                        suite: suite.clone(),
                        collect: false,
                        names,
                    });
                }
                Ok(tests)
            }
            _ => bail!("Unknown test selection"),
        }
    }
}

struct Preview {
    owner: String,
    revision: String,
    token: String,
    created: Instant,
    tests: Vec<Test>,
}

impl Preview {
    fn issue(owner: String, revision: String, tests: Vec<Test>) -> Value {
        let token = Uuid::new_v4().to_string();
        let result = json!({"token":token,"commands":tests.iter().map(Test::command).collect::<Vec<_>>(),"seconds":engine::LIMIT.as_secs()});
        let mut previews = PREVIEWS.lock().unwrap();
        previews.retain(|p| p.owner != owner && p.created.elapsed() < Duration::from_secs(180));
        previews.truncate(63);
        previews.push_front(Self {
            owner,
            revision,
            token,
            created: Instant::now(),
            tests,
        });
        result
    }

    fn consume(owner: &str, revision: &str, token: &str) -> Result<Vec<Test>> {
        let mut previews = PREVIEWS.lock().unwrap();
        let index = previews
            .iter()
            .position(|p| p.owner == owner && p.token == token)
            .context(CHANGED)?;
        let preview = previews.remove(index).unwrap();
        ensure!(
            preview.revision == revision && preview.created.elapsed() < Duration::from_secs(180),
            CHANGED
        );
        Ok(preview.tests)
    }
}

struct Active {
    scope: String,
    id: String,
    cancel: CancellationToken,
    progress: Arc<AtomicUsize>,
    total: usize,
}

fn active(path: &Path, scope: &str) -> Value {
    let live = LIVE.lock().unwrap();
    match live.get(path) {
        None => Value::Null,
        Some(run) if run.scope != scope => json!({"other":true}),
        Some(run) => {
            json!({"id":run.id,"done":run.progress.load(Ordering::Relaxed),"total":run.total,"stopping":run.cancel.is_cancelled()})
        }
    }
}

struct Reservation(PathBuf);
impl Drop for Reservation {
    fn drop(&mut self) {
        LIVE.lock().unwrap().remove(&self.0);
    }
}

async fn drive(
    reservation: Reservation,
    root: PathBuf,
    mut history: History,
    progress: Arc<AtomicUsize>,
    cancel: CancellationToken,
) -> Result<()> {
    let run = history
        .runs
        .front_mut()
        .context("Missing test reservation")?;
    let deadline = Instant::now() + engine::LIMIT;
    let before = run.proof.take();
    for test in &run.tests {
        let result = engine::run(&root, test.command(), Some(test), &cancel, deadline).await;
        let stop = matches!(result.status.as_str(), "cancelled" | "timedOut");
        run.results.push(result);
        progress.store(run.results.len(), Ordering::Relaxed);
        if stop {
            break;
        }
    }
    run.status = if let Some(row) = run
        .results
        .last()
        .filter(|r| matches!(r.status.as_str(), "cancelled" | "timedOut"))
    {
        row.status.clone()
    } else if run.results.len() == 1 {
        run.results[0].status.clone()
    } else if run.results.iter().all(|r| r.status == "passed") {
        "passed".into()
    } else {
        "failed".into()
    };
    if before.is_some() && before == super::proof::stamp(&root, &cancel).await {
        run.proof = before;
    }
    let _gate = LOCKS.lock(&reservation.0.to_string_lossy()).await;
    history.save(&reservation.0).await
}

async fn directory(agent: &Value, workspace: &Value) -> Result<PathBuf> {
    let (root, folder) = tokio::try_join!(
        fs::canonicalize(required(agent, "cwd")?),
        fs::canonicalize(required(workspace, "cwd")?)
    )?;
    ensure!(
        root.starts_with(folder) && fs::metadata(&root).await?.is_dir(),
        "Session is outside the selected project directory"
    );
    Ok(root)
}

fn history_path(home: &Path, project: &str) -> PathBuf {
    home.join("checks").join(format!(
        "{}.json",
        hex::encode(Sha256::digest(project.as_bytes()))
    ))
}

fn directory_scope(project: &str, agent: &Value, root: &Path) -> Result<String> {
    let canonical = root.to_str().context("Test directory must be UTF-8")?;
    Ok(hex::encode(Sha256::digest(
        json!([project, agent["workspaceId"], agent["cwd"], canonical]).to_string(),
    )))
}

pub(super) async fn proof_runs(
    home: &Path,
    project: &str,
    agent: &Value,
    root: &Path,
) -> Result<Vec<Value>> {
    let scope = directory_scope(project, agent, root)?;
    let history = History::load(&history_path(home, project)).await?;
    Ok(history
        .runs
        .into_iter()
        .filter(|run| run.scope == scope && !run.tests.iter().any(|test| test.collect))
        .map(|run| {
            let commands = run.tests.iter().map(Test::command).collect::<Vec<_>>();
            let results = run
                .results
                .iter()
                .map(|row| {
                    json!({"command":row.command, "exitCode":row.exit_code, "status":row.status,
                    "durationMs":row.duration_ms, "partial":row.partial})
                })
                .collect::<Vec<_>>();
            json!({"id":run.id, "status":run.status, "startedAt":run.started_at,
                "proof":run.proof, "commands":commands, "results":results})
        })
        .collect())
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    perform(manager, context, agent, workspace, input, false).await
}

pub(super) async fn perform(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
    changes: bool,
) -> Result<Value> {
    let action = required(input, "action")?;
    let app = manager.app()?;
    let project_id = required(workspace, "projectId")?;
    let workspace_id = required(agent, "workspaceId")?;
    let path = history_path(&app.home, project_id);
    let root = directory(agent, workspace).await?;
    let scope = directory_scope(project_id, agent, &root)?;
    let allowed = || {
        context.is_live()
            && !context.is_host_channel()
            && !context.is_routed()
            && context.principal()["kind"] == "owner"
            && context.allows("workspace.read")
            && context.allows("workspace.write")
            && context.allows("daemon.manage")
    };
    if action == "status" {
        return Ok(json!({"active":active(&path,&scope)}));
    }
    if action == "cancel" {
        ensure!(allowed(), "Session tool not permitted");
        let id = required(input, "runId")?;
        let live = LIVE.lock().unwrap();
        let run = live
            .get(&path)
            .filter(|run| run.id == id && run.scope == scope)
            .context(CHANGED)?;
        run.cancel.cancel();
        return Ok(json!({"stopping":true}));
    }
    let plan = if changes {
        let project = discovery::inspect(&root).await?;
        let python = project.suites.contains(&Suite::Pytest);
        let scripts = project
            .suites
            .iter()
            .filter_map(|suite| match suite {
                Suite::Npm(script) => Some(script.clone()),
                _ => None,
            })
            .collect();
        let mut plan =
            super::selection::analyze(&root, context.cancellation(), python, scripts, MAX_SELECTED)
                .await?;
        plan.partial |= project.partial;
        Some((plan, project.manifest))
    } else {
        None
    };
    let _gate = LOCKS.lock(&path.to_string_lossy()).await;
    let mut history = History::load(&path).await?;
    if action == "detail" {
        let run = history.find(&scope, required(input, "runId")?)?;
        let mut detail = run.summary();
        detail["results"] = Value::Array(run.results.iter().map(|r| json!({"command":r.command,"status":r.status,"exitCode":r.exit_code,"output":r.output,"durationMs":r.duration_ms,"truncated":r.truncated,"partial":r.partial,"count":r.names.len()})).collect());
        return Ok(detail);
    }
    let project = discovery::inspect(&root).await?;
    let mut revision = history.revision(&scope, &project);
    if let Some((plan, manifest)) = &plan {
        ensure!(manifest == &project.manifest, CHANGED);
        revision.push_str(&plan.revision);
        if action == "scan" {
            return Ok(
                json!({"projectId":project_id, "revision":revision, "active":active(&path,&scope), "plan":plan}),
            );
        }
    }
    if action == "list" {
        let suites = project.suites.iter().map(|suite| {
            let index = history.catalogue(&scope, &project, suite);
            json!({"command":suite.command(),"collect":suite.supports_cases(),"cases":index.map(|r| &r.names),"partial":index.is_some_and(|r| r.partial)})
        }).collect::<Vec<_>>();
        let runs = history
            .runs
            .iter()
            .filter(|run| run.scope == scope)
            .map(Run::summary)
            .collect::<Vec<_>>();
        return Ok(
            json!({"projectId":project_id,"revision":revision,"runs":runs,"suites":suites,"partial":project.partial,"active":active(&path,&scope),"maxSelected":MAX_SELECTED}),
        );
    }
    ensure!(allowed(), "Session tool not permitted");
    ensure!(
        input["revision"] == revision
            && input["projectId"] == project_id
            && !LIVE.lock().unwrap().contains_key(&path),
        CHANGED
    );
    let owner = json!([
        context.source_id(),
        context.session_id(),
        agent["id"],
        scope,
        path.to_string_lossy()
    ])
    .to_string();
    let selection_stamp = plan.as_ref().map(|(plan, _)| {
        if plan.partial {
            None
        } else {
            super::proof::sampled_stamp(&root, &plan.revision)
        }
    });
    let tests = match action {
        "preview" if changes => plan
            .context(CHANGED)?
            .0
            .selected
            .into_iter()
            .map(|choice| Test {
                suite: Suite::Focused(choice.test),
                collect: false,
                names: Vec::new(),
            })
            .collect(),
        "preview" => history.select(&scope, &project, input)?,
        "confirm" => Preview::consume(&owner, &revision, required(input, "token")?)?,
        _ => bail!("Unknown test action"),
    };
    ensure!(
        (1..=MAX_SELECTED).contains(&tests.len()),
        "Select 1–12 tests"
    );
    for test in &tests {
        test.validate(&root, &project.suites).await?;
    }
    app.projects.assert_automation_allowed(workspace_id).await?;
    super::desk::reauthorize(manager, context, agent, workspace).await?;
    if action == "preview" {
        return Ok(Preview::issue(owner, revision, tests));
    }
    let id = Uuid::new_v4().to_string();
    let progress = Arc::new(AtomicUsize::new(0));
    let cancel = app.cancel.child_token();
    let total = tests.len();
    history.runs.push_front(Run {
        id: id.clone(),
        scope: scope.clone(),
        manifest: project.manifest,
        proof: None,
        started_at: chrono::Utc::now()
            .format("%Y-%m-%d %H:%M:%S UTC")
            .to_string(),
        status: "running".into(),
        tests,
        results: Vec::new(),
    });
    history.save(&path).await?;
    if let Some(stamp) = selection_stamp {
        history.runs[0].proof = stamp;
    } else if !history.runs[0].tests.iter().any(|test| test.collect) {
        history.runs[0].proof = super::proof::stamp(&root, &cancel).await;
    }
    // Persist an unrepeatable reservation before starting any process. Never
    // resume one after a restart, lost connection or stale workspace binding.
    let agent_id = required(agent, "id")?;
    manager.authorize(context.principal(), agent_id).await?;
    let current = manager
        .agent_snapshot(agent_id)
        .await?
        .context("Session no longer exists")?;
    let folder = app
        .projects
        .workspace(workspace_id)
        .await?
        .context("Session directory no longer exists")?;
    ensure!(
        current["archivedAt"].is_null()
            && current["internal"] != true
            && current["workspaceId"] == workspace_id
            && current["cwd"] == agent["cwd"]
            && folder["archivedAt"].is_null()
            && folder["untrustedSource"].is_null()
            && folder["projectId"] == project_id
            && folder["cwd"] == workspace["cwd"]
            && directory(&current, &folder).await? == root
            && app
                .projects
                .project(project_id)
                .await?
                .is_some_and(|p| p["archivedAt"].is_null())
            && allowed()
            && !cancel.is_cancelled(),
        "Session moved or was archived; reopen session tools"
    );
    LIVE.lock().unwrap().insert(
        path.clone(),
        Active {
            scope: scope.clone(),
            id,
            cancel: cancel.clone(),
            progress: progress.clone(),
            total,
        },
    );
    let live = active(&path, &scope);
    let reservation = Reservation(path);
    tokio::spawn(async move {
        if let Err(error) = drive(reservation, root, history, progress, cancel).await {
            tracing::warn!(%error, "Unable to save test outcomes");
        }
    });
    Ok(json!({"active":live}))
}

#[cfg(test)]
mod tests;
