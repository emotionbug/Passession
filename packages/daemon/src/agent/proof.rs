//! Requirement links are owner decisions, not text matches. Store only exact
//! identities and content hashes; rederive every verdict from host observations.
mod runs;

use super::{
    AgentManager, changes, checks, desk, missions, required, selection, storage, text, verification,
};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use runs::Run;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};
use tokio::{fs, io::AsyncReadExt};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const CHANGED: &str = "Review changed. Refresh first.";
const MAX_BYTES: usize = 1024 * 1024;
const MAX_FILES: usize = 16;
const MAX_RUNS: usize = 8;
const MAX_EXTRA: usize = 32;
static LOCKS: LazyLock<storage::KeyLocks> = LazyLock::new(storage::KeyLocks::default);

fn key(value: &impl Serialize) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}

async fn checkout(root: &Path, cancel: &CancellationToken) -> Option<selection::Checkout> {
    let token = cancel.child_token();
    let _guard = token.clone().drop_guard();
    tokio::time::timeout(Duration::from_secs(8), selection::checkout(root, &token))
        .await
        .ok()?
        .ok()
}

pub(super) fn sampled_stamp(root: &Path, revision: &str) -> Option<String> {
    key(&(root, revision)).ok()
}

// A checkout which could only be sampled in part cannot establish a pass.
// The run itself remains available in its native history in every case.
pub(super) async fn stamp(cwd: &Path, cancel: &CancellationToken) -> Option<String> {
    if cancel.is_cancelled() {
        return None;
    }
    let root = fs::canonicalize(cwd).await.ok()?;
    let tree = checkout(&root, cancel).await?;
    if tree.partial || cancel.is_cancelled() {
        return None;
    }
    sampled_stamp(&root, &tree.revision)
}

/// Recover implementation choices on a clean checkout too. Compare trees only:
/// no worktree filters, external diffs or text converters. This is a source of
/// file names, never a substitute for a current digest or a test result.
async fn committed(root: &Path, cancel: &CancellationToken) -> Result<BTreeSet<String>> {
    let args = [
        "-c",
        "core.fsmonitor=false",
        "--no-pager",
        "diff-tree",
        "--root",
        "--no-commit-id",
        "--no-ext-diff",
        "--no-textconv",
        "--name-only",
        "--relative",
        "--no-renames",
        "--diff-filter=AM",
        "-r",
        "-z",
        "HEAD",
        "--",
        ".",
    ]
    .map(str::to_owned);
    let env = BTreeMap::from([
        ("GIT_NO_LAZY_FETCH".into(), "1".into()),
        ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
    ]);
    let bytes = crate::git::command::checked(
        root,
        &args,
        &env,
        cancel.clone(),
        1024 * 1024,
        Duration::from_secs(4),
    )
    .await?;
    Ok(std::str::from_utf8(&bytes)?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect())
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    revision: String,
    extra: BTreeMap<String, String>,
    links: BTreeMap<String, Links>,
}

#[derive(Serialize, Deserialize)]
struct Links {
    requirement: String,
    files: BTreeMap<String, String>,
    runs: BTreeSet<String>,
}

impl Store {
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
        ensure!(bytes.len() <= MAX_BYTES, "Proof matrix too large");
        Ok(serde_json::from_slice(&bytes)?)
    }
}

#[derive(Serialize)]
struct Requirement {
    id: String,
    kind: &'static str,
    title: String,
    brief: String,
    ready: bool,
    #[serde(skip)]
    signature: String,
}

fn requirements(board: &Value, agent: &Value, store: &Store) -> Result<Vec<Requirement>> {
    let mut rows = Vec::new();
    for task in board["tasks"].as_array().context("Invalid mission board")? {
        if task["workspaceId"] != agent["workspaceId"] || task["cwd"] != agent["cwd"] {
            continue;
        }
        let number = task["id"].as_u64().context("Invalid card")?;
        let spec = &task["spec"];
        let latest = task["attempts"].as_array().and_then(|list| list.last());
        rows.push(Requirement {
            id: format!("card:{number}"),
            kind: "card",
            title: format!("#{number} · {}", required(spec, "title")?),
            brief: required(spec, "brief")?.to_string(),
            ready: matches!(text(task, "lane"), Some("review" | "done")) && task["queued"] != true,
            signature: key(&(spec, latest.map(|a| &a["agentId"])))?,
        });
    }
    // Final checks are project-wide descriptions, not commands or worker claims.
    for (index, item) in board["finalChecks"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        rows.push(Requirement {
            id: format!("criterion:{index}"),
            kind: "criterion",
            title: item.as_str().context("Invalid criterion")?.into(),
            brief: String::new(),
            ready: true,
            signature: key(&(&board["goal"], item))?,
        });
    }
    for (id, title) in &store.extra {
        rows.push(Requirement {
            id: id.clone(),
            kind: "extra",
            title: title.clone(),
            brief: String::new(),
            ready: true,
            signature: key(title)?,
        });
    }
    Ok(rows)
}

#[derive(Serialize)]
struct File {
    #[serde(skip)]
    digest: String,
    changed: bool,
    committed: bool,
    captures: BTreeSet<u64>,
}

#[derive(Default)]
struct Evidence {
    files: BTreeMap<String, File>,
    runs: Vec<Run>,
    stamp: Option<String>,
    limited: bool,
}

impl Evidence {
    fn files(
        &mut self,
        tree: &selection::Checkout,
        board: &Value,
        agent: &Value,
        sets: &Value,
        store: &Store,
        head: &BTreeSet<String>,
    ) -> Result<()> {
        let mut captures: BTreeMap<&str, BTreeSet<u64>> = BTreeMap::new();
        let mut attempts = BTreeMap::new();
        for task in board["tasks"].as_array().context("Invalid mission board")? {
            if task["workspaceId"] != agent["workspaceId"] || task["cwd"] != agent["cwd"] {
                continue;
            }
            for attempt in task["attempts"].as_array().into_iter().flatten() {
                attempts.insert(
                    required(attempt, "agentId")?,
                    task["id"].as_u64().context("Invalid card")?,
                );
            }
        }
        for set in sets.as_array().into_iter().flatten() {
            let Some(card) = attempts.get(required(set, "agent")?) else {
                continue;
            };
            self.limited |= set["omitted"] != 0;
            for file in set["files"].as_array().into_iter().flatten() {
                let path = required(file, "path")?;
                if file["changed"] == true
                    && file["conflict"] == false
                    && tree
                        .digests
                        .get(path)
                        .is_some_and(|digest| file["digest"] == *digest)
                {
                    captures.entry(path).or_default().insert(*card);
                }
            }
        }
        // Keep already linked files available after a commit, but never after
        // a content change unless the new version has its own change evidence.
        let linked = store
            .links
            .values()
            .flat_map(|links| links.files.iter())
            .filter(|(path, hash)| tree.digests.get(*path) == Some(*hash))
            .map(|(path, _)| path.as_str());
        for path in linked
            .chain(captures.keys().copied())
            .chain(tree.changed.iter().chain(head).map(String::as_str))
        {
            if self.files.contains_key(path) {
                continue;
            }
            if self.files.len() >= 2048 {
                self.limited = true;
                break;
            }
            let Some(digest) = tree.digests.get(path) else {
                self.limited = true;
                continue;
            };
            if changes::validate_path(path).is_err() || path.contains(['#', '%']) {
                self.limited = true;
                continue;
            }
            self.files.insert(
                path.into(),
                File {
                    digest: digest.clone(),
                    changed: tree.changed.contains(path),
                    committed: head.contains(path),
                    captures: captures.get(path).cloned().unwrap_or_default(),
                },
            );
        }
        Ok(())
    }

    fn row(&self, requirement: &Requirement, links: Option<&Links>) -> Value {
        let mut files = Vec::new();
        let mut runs = Vec::new();
        let changed = links.is_some_and(|links| links.requirement != requirement.signature);
        let mut stale = changed;
        let mut verified = false;
        let mut incomplete = false;
        let mut failed = false;
        if let Some(links) = links {
            for (path, digest) in &links.files {
                let current = self
                    .files
                    .get(path)
                    .is_some_and(|file| file.digest == *digest);
                stale |= !current;
                files.push(json!({"path":path,"current":current}));
            }
            for id in &links.runs {
                let run = self.runs.iter().find(|r| r.id == *id);
                stale |= run.is_none_or(|r| r.stale);
                if let Some(run) = run {
                    failed |= run.failed;
                    incomplete |= !run.passed || !run.stamped;
                    // Final verification accepts arbitrary owner commands. A
                    // successful shell exit alone does not establish a test.
                    verified |= !run.verification && run.passed && run.stamped;
                }
                runs.push(id);
            }
        }
        let status = if stale {
            "stale"
        } else if failed {
            "failed"
        } else if files.is_empty() {
            "missing"
        } else if incomplete || !verified || !requirement.ready {
            "unverified"
        } else {
            "satisfied"
        };
        json!({"requirement":requirement,"changed":changed,"files":files,"runs":runs,"status":status})
    }

    fn save(&self, store: &mut Store, rows: &[Requirement], input: &Value) -> Result<String> {
        let id = required(input, "id")?;
        let selected = rows.iter().find(|r| r.id == id);
        ensure!(id.is_empty() || selected.is_some(), CHANGED);
        let (id, signature) = if let Some(row) = selected.filter(|row| row.kind != "extra") {
            (id.to_owned(), row.signature.clone())
        } else {
            let title = required(input, "title")?.trim();
            ensure!(
                !title.is_empty() && title.len() <= 512 && !title.chars().any(char::is_control),
                "Invalid requirement"
            );
            let id = if id.is_empty() {
                ensure!(store.extra.len() < MAX_EXTRA, "Too many requirements");
                format!("extra:{}", Uuid::new_v4())
            } else {
                id.into()
            };
            store.extra.insert(id.clone(), title.into());
            (id, key(&title)?)
        };
        let names = input["files"].as_array().context(CHANGED)?;
        let tests = input["runs"].as_array().context(CHANGED)?;
        ensure!(
            names.len() <= MAX_FILES && tests.len() <= MAX_RUNS,
            "Too many proof links"
        );
        let mut files = BTreeMap::new();
        for name in names {
            let path = name.as_str().context(CHANGED)?;
            let file = self.files.get(path).context(CHANGED)?;
            ensure!(
                files.insert(path.into(), file.digest.clone()).is_none(),
                CHANGED
            );
        }
        let mut runs = BTreeSet::new();
        for item in tests {
            let run = item.as_str().context(CHANGED)?;
            ensure!(
                self.runs.iter().any(|r| r.id == run) && runs.insert(run.to_owned()),
                CHANGED
            );
        }
        if files.is_empty() && runs.is_empty() {
            store.links.remove(&id);
        } else {
            store.links.insert(
                id.clone(),
                Links {
                    requirement: signature,
                    files,
                    runs,
                },
            );
        }
        Ok(id)
    }
}

fn reviewed(input: &Value, observed: &str, store: &Store) -> Result<()> {
    ensure!(
        input["revision"] == key(&(observed, &store.revision))?,
        CHANGED
    );
    Ok(())
}

async fn directory(agent: &Value, workspace: &Value) -> Result<(PathBuf, PathBuf)> {
    let (root, base) = tokio::try_join!(
        fs::canonicalize(required(agent, "cwd")?),
        fs::canonicalize(required(workspace, "cwd")?)
    )?;
    ensure!(
        root.starts_with(&base) && fs::metadata(&root).await?.is_dir(),
        "Session or directory changed"
    );
    Ok((root, base))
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
    let project = required(workspace, "projectId")?;
    ensure!(
        input["projectId"] == project,
        "Session or directory changed"
    );
    let cwd = Path::new(required(agent, "cwd")?);
    let paths = directory(agent, workspace).await?;
    let (root, base) = &paths;
    let scope = key(&(project, &agent["workspaceId"], cwd, root, base))?;
    let path = app.home.join("proof").join(format!("{scope}.json"));
    let cancel = context.cancellation();
    let _gate = tokio::select! {guard=LOCKS.lock(&scope)=>guard,_=cancel.cancelled()=>bail!("Request cancelled")};
    let status = json!({"action":"status"});
    let sources = async {
        tokio::try_join!(
            Store::load(&path),
            missions::snapshot(manager, project),
            changes::proof_sets(&app.home, project, cwd),
            checks::proof_runs(&app.home, project, agent, root),
            verification::execute(manager, context, agent, workspace, &status)
        )
    };
    let (sources, tree) = tokio::join!(sources, checkout(root, &cancel));
    let (mut store, board, sets, history, last) = sources?;
    let mut evidence = Evidence::default();
    if let Some(tree) = tree.as_ref() {
        if !tree.partial {
            evidence.stamp = sampled_stamp(root, &tree.revision);
        }
        let head = committed(root, &cancel).await.unwrap_or_else(|_| {
            evidence.limited = true;
            BTreeSet::new()
        });
        evidence.files(tree, &board, agent, &sets, &store, &head)?;
    }
    evidence.runs = runs::collect(&history, &last["run"], evidence.stamp.as_deref())?;
    let mut rows = requirements(&board, agent, &store)?;
    let observed = key(&(
        &scope,
        &board["revision"],
        tree.as_ref().map(|t| &t.revision),
        &evidence.stamp,
        &sets,
        &evidence.runs,
        evidence
            .files
            .iter()
            .filter_map(|(path, file)| file.committed.then_some(path))
            .collect::<Vec<_>>(),
    ))?;
    ensure!(
        context.is_live() && !cancel.is_cancelled(),
        "Request cancelled"
    );
    ensure!(
        paths == directory(agent, workspace).await?,
        "Session or directory changed"
    );
    desk::reauthorize(manager, context, agent, workspace).await?;
    let mut selected = String::new();
    if action != "list" {
        reviewed(input, &observed, &store)?;
        match action {
            "locate" => {
                let file = required(input, "path")?;
                ensure!(evidence.files.contains_key(file), CHANGED);
                let relative = root.strip_prefix(base)?.join(file);
                return Ok(
                    json!({"projectId":project,"file":file,"path":relative.to_str().context(CHANGED)?.replace('\\',"/")}),
                );
            }
            "save" => selected = evidence.save(&mut store, &rows, input)?,
            "remove" => {
                let id = required(input, "id")?;
                ensure!(
                    input["confirmed"] == true && store.extra.remove(id).is_some(),
                    CHANGED
                );
                store.links.remove(id);
            }
            _ => bail!("Unknown proof action"),
        }
        rows = requirements(&board, agent, &store)?;
        store.links.retain(|id, _| rows.iter().any(|r| r.id == *id));
        evidence.files.retain(|path, file| {
            file.changed
                || file.committed
                || !file.captures.is_empty()
                || store
                    .links
                    .values()
                    .any(|l| l.files.get(path) == Some(&file.digest))
        });
        store.revision = Uuid::new_v4().to_string();
        let bytes = serde_json::to_vec(&store)?;
        ensure!(bytes.len() <= MAX_BYTES, "Proof matrix too large");
        ensure!(
            missions::snapshot(manager, project).await?["revision"] == board["revision"],
            CHANGED
        );
        desk::reauthorize(manager, context, agent, workspace).await?;
        ensure!(
            paths == directory(agent, workspace).await?,
            "Session or directory changed"
        );
        ensure!(
            context.allows("automation.manage") && !cancel.is_cancelled(),
            "Session tool not permitted"
        );
        storage::atomic_bytes(&path, &bytes).await?;
    }
    let items = rows
        .iter()
        .map(|r| evidence.row(r, store.links.get(&r.id)))
        .collect::<Vec<_>>();
    Ok(
        json!({"projectId":project,"revision":key(&(&observed,&store.revision))?,"rows":items,
        "files":evidence.files,"runs":evidence.runs,"selected":selected,"limited":evidence.limited,
        "unstamped":evidence.stamp.is_none(),"maxFiles":MAX_FILES,"maxRuns":MAX_RUNS,"maxExtra":MAX_EXTRA}),
    )
}

#[cfg(test)]
mod tests;
