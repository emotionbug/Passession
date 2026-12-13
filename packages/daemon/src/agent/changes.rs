//! Exact-file work sets. A captured interval is evidence, not authorization:
//! review decisions, worktree writes and Git commits are separate operations.
mod blocks;
mod files;
mod git;
#[cfg(test)]
mod tests;

use super::{AgentManager, required, storage, text};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use git::Repo;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_FILE: usize = 128 * 1024;
const MAX_FILES: usize = 24;
const MAX_STORE: usize = 12 * 1024 * 1024;
const MAX_SET: usize = 512 * 1024;
static PROJECTS: LazyLock<storage::KeyLocks> = LazyLock::new(storage::KeyLocks::default);
static REPOS: LazyLock<storage::KeyLocks> = LazyLock::new(storage::KeyLocks::default);

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
fn unsafe_char(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{200b}'..='\u{200f}'|'\u{feff}')
}
pub(super) fn validate_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && path.len() <= 320
            && !path.contains(['\\', ':', '*', '?', '[', ']'])
            && !path.chars().any(|c| unsafe_char(c) || c.is_control()),
        "Use an exact relative file path"
    );
    for part in path.split('/') {
        let lower = part.to_lowercase();
        ensure!(
            !part.is_empty()
                && part.trim() == part
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !super::memory::sensitive(part)
                && !matches!(
                    lower.as_str(),
                    "id_rsa"
                        | "id_ed25519"
                        | "id_dsa"
                        | "id_ecdsa"
                        | "node_modules"
                        | "git~1"
                        | "netrc"
                        | "kubeconfig"
                )
                && ![
                    ".pem",
                    ".p12",
                    ".pfx",
                    ".key",
                    ".jks",
                    ".keystore",
                    ".kdbx",
                    ".der",
                    ".env",
                    ".gpg",
                    ".crt"
                ]
                .iter()
                .any(|ext| lower.ends_with(ext)),
            "Hidden, private or unsafe paths cannot be captured"
        );
    }
    Ok(())
}
pub(super) fn safe_text(value: &str) -> Result<()> {
    static PRIVATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
        r#"(?i)-----BEGIN .*PRIVATE KEY|\b(?:bearer|basic)\s+\S+|(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|AKIA|ASIA|AIza)[a-z0-9_-]{8,}|://[^/\s]+:[^/\s]+@|"#,
        r#"(?:pass(?:word|wd|phrase)|private[ _-]?key|secret|token|api[ _-]?key|access[ _-]?key|authorization|cookie|credential|비밀번호|비밀키|인증키|토큰)["']?\s*[:=]\s*\S|\$\$SEC[0-9]+\$\$"#
    )).expect("credential pattern")
    });
    ensure!(
        value.len() <= MAX_FILE && !value.chars().any(unsafe_char) && !PRIVATE.is_match(value),
        "Unsupported, oversized or sensitive text"
    );
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Image {
    text: String,
    mode: u32,
}
#[derive(Serialize, Deserialize)]
struct Tracked {
    path: String,
    before: Option<Image>,
    after: Option<Image>,
    original: git::State,
    current: git::State,
    conflict: bool,
    applied: BTreeSet<usize>,
    accepted: BTreeSet<usize>,
    rejected: BTreeSet<usize>,
    committed: BTreeSet<usize>,
}
impl Tracked {
    fn render(&self, blocks: &[blocks::Block]) -> Result<Option<Image>> {
        ensure!(
            self.applied.iter().all(|&i| i < blocks.len()),
            "Invalid capture state"
        );
        blocks::project(
            &self.before,
            &self.after,
            &self.before,
            blocks,
            &self.applied,
        )
    }
    fn finalize(&mut self, after: Option<Image>, proposal: bool) {
        if let (Some(old), Some(new)) = (&self.before, &after) {
            self.conflict |= old.mode != new.mode;
        }
        self.after = after;
        if !proposal {
            self.applied = (0..blocks::diff(&self.before, &self.after).len()).collect();
        }
    }
    fn view(&self, done: bool, detail: bool) -> Value {
        let mut result = json!({"path":self.path,"staged":self.original.staged(),"unstaged":self.original.unstaged(&self.before),"tracked":self.original.tracked(),"conflict":self.conflict,"changed":done && self.before!=self.after,"created":done && self.before.is_none() && self.after.is_some(),"deleted":done && self.before.is_some() && self.after.is_none()});
        if done && detail {
            let old = blocks::lines(&self.before);
            let new = blocks::lines(&self.after);
            result["blocks"]=Value::Array(blocks::diff(&self.before,&self.after).into_iter().enumerate().map(|(i,h)| {
                let context=old[h.old.start.saturating_sub(1)..h.old.start].concat();
                json!({"line":h.old.start+1,"newLine":h.new.start+1,"context":context,"old":old[h.old].concat(),"new":new[h.new].concat(),"applied":self.applied.contains(&i),"approved":self.accepted.contains(&i),"rejected":self.rejected.contains(&i),"committed":self.committed.contains(&i)})
            }).collect());
        }
        result
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Kind {
    Mission,
    Manual,
    Proposal,
}
#[derive(Serialize, Deserialize)]
struct Event {
    at: i64,
    action: String,
    path: String,
    blocks: BTreeSet<usize>,
    sha: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Set {
    id: String,
    kind: Kind,
    agent: String,
    cwd: PathBuf,
    start: i64,
    end: Option<i64>,
    repo: Repo,
    files: Vec<Tracked>,
    history: Vec<Event>,
    omitted: usize,
}
impl Set {
    fn summary(&self) -> Value {
        json!({"id":self.id,"kind":self.kind,"agent":self.agent,"start":self.start,"end":self.end,"omitted":self.omitted,"count":self.files.len(),"branch":self.repo.branch,"head":self.repo.head})
    }
    async fn capture(
        repo: Repo,
        cwd: &Path,
        agent: &str,
        kind: Kind,
        paths: &[String],
        cancel: &CancellationToken,
    ) -> Result<Self> {
        ensure!(
            !paths.is_empty() && paths.len() <= MAX_FILES,
            "Select 1–24 exact files"
        );
        let mut files = Vec::new();
        let mut seen = BTreeSet::new();
        let mut bytes = 0;
        for path in paths {
            validate_path(path)?;
            ensure!(seen.insert(path.to_lowercase()), "Repeated file path");
            let state = repo.state(cwd, path, cancel).await?;
            let before = files::read(cwd, path)?;
            bytes += before.as_ref().map_or(0, |i| i.text.len());
            ensure!(bytes <= MAX_SET, "Capture exceeds 512 KiB");
            files.push(Tracked {
                path: path.clone(),
                before,
                after: None,
                original: state.clone(),
                current: state,
                conflict: false,
                applied: BTreeSet::new(),
                accepted: BTreeSet::new(),
                rejected: BTreeSet::new(),
                committed: BTreeSet::new(),
            });
        }
        ensure!(
            repo == Repo::open(cwd, cancel).await?,
            "Checkout changed during capture"
        );
        Ok(Self {
            id: Uuid::new_v4().to_string(),
            kind,
            agent: agent.into(),
            cwd: cwd.into(),
            start: now(),
            end: None,
            repo,
            omitted: paths.len() - files.len(),
            files,
            history: Vec::new(),
        })
    }
    async fn finish(&mut self, cancel: &CancellationToken) -> Result<()> {
        if self.end.is_some() {
            return Ok(());
        }
        let repo = Repo::open(&self.cwd, cancel).await;
        let mut bytes = 0;
        for file in &mut self.files {
            let Ok(repo) = &repo else {
                file.conflict = true;
                file.after = file.before.clone();
                self.omitted += 1;
                continue;
            };
            let state = repo.state(&self.cwd, &file.path, cancel).await;
            file.conflict = repo != &self.repo || state.as_ref().ok() != Some(&file.current);
            match files::read(&self.cwd, &file.path) {
                Ok(image)
                    if state.is_ok()
                        && bytes + image.as_ref().map_or(0, |s| s.text.len()) <= MAX_SET =>
                {
                    bytes += image.as_ref().map_or(0, |s| s.text.len());
                    file.finalize(image, false);
                }
                _ => {
                    file.conflict = true;
                    file.after = file.before.clone();
                    self.omitted += 1;
                }
            }
        }
        ensure!(!cancel.is_cancelled(), "Capture cancelled");
        self.end = Some(now());
        Ok(())
    }
    async fn change(
        &mut self,
        input: &Value,
        action: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        ensure!(self.end.is_some(), "Finish the capture first");
        let path = required(input, "path")?;
        let file = self
            .files
            .iter_mut()
            .find(|f| f.path == path)
            .context("File not captured")?;
        let blocks = blocks::diff(&file.before, &file.after);
        let selected: BTreeSet<usize> = serde_json::from_value(input["blocks"].clone())?;
        ensure!(
            !selected.is_empty()
                && selected
                    .iter()
                    .all(|i| *i < blocks.len() && !file.committed.contains(i)),
            "Select uncommitted blocks"
        );
        let mut sha = None;
        match action {
            "approve" => {
                file.accepted.extend(&selected);
                file.rejected.retain(|i| !selected.contains(i));
            }
            "reject" => {
                file.rejected.extend(&selected);
                file.accepted.retain(|i| !selected.contains(i));
            }
            "restore" | "apply" | "commit" => {
                ensure!(
                    !file.conflict,
                    "Conflict: HEAD, mode, index or file changed during capture"
                );
                let expected = file.render(&blocks)?;
                self.repo.fence(&self.cwd, file, &expected, cancel).await?;
                let apply = action == "apply";
                ensure!(
                    selected.iter().all(|i| file.applied.contains(i) != apply),
                    "Select blocks with the same application state"
                );
                ensure!(
                    action == "restore" || selected.is_subset(&file.accepted),
                    "Approve selected blocks first"
                );
                if action == "commit" {
                    let (id, state) = self
                        .repo
                        .commit(
                            &self.cwd,
                            file,
                            &selected,
                            required(input, "message")?,
                            cancel,
                        )
                        .await?;
                    file.current = state;
                    file.committed.extend(&selected);
                    self.repo.head = Some(id.clone());
                    sha = Some(id);
                } else {
                    if apply {
                        file.applied.extend(&selected);
                    } else {
                        file.applied.retain(|i| !selected.contains(i));
                    }
                    let next = file.render(&blocks)?;
                    ensure!(next != expected, "The selection is unchanged");
                    files::replace(&self.cwd, path, &expected, &next)?;
                }
            }
            _ => bail!("Unknown change action"),
        }
        if self.history.len() >= 128 {
            self.history.remove(0);
        }
        self.history.push(Event {
            at: now(),
            action: action.into(),
            path: path.into(),
            blocks: selected,
            sha,
        });
        Ok(())
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    revision: String,
    sets: Vec<Set>,
}
fn store_path(home: &Path, project: &str) -> PathBuf {
    home.join("changes").join(format!(
        "{}.json",
        hex::encode(Sha256::digest(project.as_bytes()))
    ))
}
impl Store {
    async fn load(path: &Path) -> Result<Self> {
        let file = match tokio::fs::File::open(path).await {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_STORE as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(bytes.len() <= MAX_STORE, "Change archive too large");
        Ok(serde_json::from_slice(&bytes)?)
    }
    async fn save(&mut self, path: &Path, keep: &str) -> Result<()> {
        self.revision = Uuid::new_v4().to_string();
        loop {
            let bytes = serde_json::to_vec(self)?;
            if self.sets.len() <= 24 && bytes.len() <= MAX_STORE {
                return storage::atomic_bytes(path, &bytes).await;
            }
            let i = self
                .sets
                .iter()
                .position(|s| s.id != keep && s.end.is_some())
                .context("Finish or remove old captures first")?;
            self.sets.remove(i);
        }
    }
    fn append(&mut self, set: Set) -> Result<String> {
        ensure!(
            !self.sets.iter().any(|s| s.end.is_none()
                && s.files.iter().any(|a| set
                    .files
                    .iter()
                    .any(|b| s.cwd.join(&a.path) == set.cwd.join(&b.path)))),
            "Another capture owns a selected file"
        );
        let id = set.id.clone();
        self.sets.push(set);
        Ok(id)
    }
}

pub(super) fn proof_text(cwd: &Path, path: &str) -> Result<Option<String>> {
    Ok(files::read(cwd, path)?.map(|image| image.text))
}

#[derive(Serialize)]
pub(super) struct CapturedBlock {
    pub id: String,
    kind: Kind,
    pub agent: String,
    pub path: String,
    pub number: usize,
    pub line: usize,
    pub start: i64,
    pub conflict: bool,
    pub sha: Option<String>,
    #[serde(skip)]
    pub digest: [u8; 32],
}

// Compare only the removed/added lines. Git's display diff and captures do
// not necessarily have the same line offsets, context, or final LF marker.
pub(super) async fn trace_blocks(
    home: &Path,
    project: &str,
    cwd: PathBuf,
    paths: BTreeSet<String>,
    cancel: CancellationToken,
) -> Result<(Vec<CapturedBlock>, bool)> {
    let store = Store::load(&store_path(home, project)).await?;
    tokio::task::spawn_blocking(move || {
        let mut rows = Vec::new();
        let mut examined = 0;
        for set in store
            .sets
            .iter()
            .rev()
            .filter(|s| s.cwd == cwd && s.end.is_some())
        {
            for file in &set.files {
                ensure!(!cancel.is_cancelled(), "Request cancelled");
                if !paths.contains(&file.path) || file.applied.is_empty() {
                    continue;
                }
                examined += 1;
                if examined > 64 {
                    return Ok((rows, true));
                }
                let old = blocks::lines(&file.before);
                let new = blocks::lines(&file.after);
                for (i, hunk) in blocks::diff(&file.before, &file.after)
                    .into_iter()
                    .enumerate()
                {
                    if !file.applied.contains(&i) {
                        continue;
                    }
                    if rows.len() == 1024 {
                        return Ok((rows, true));
                    }
                    let mut digest = Sha256::new();
                    for (prefix, lines) in [(b'-', &old[hunk.old]), (b'+', &new[hunk.new.clone()])]
                    {
                        for line in lines {
                            digest.update([prefix]);
                            digest.update(line.strip_suffix('\n').unwrap_or(line));
                            digest.update(b"\n");
                        }
                    }
                    let sha = set
                        .history
                        .iter()
                        .rev()
                        .find(|event| {
                            event.action == "commit"
                                && event.path == file.path
                                && event.blocks.contains(&i)
                        })
                        .and_then(|event| event.sha.clone());
                    rows.push(CapturedBlock {
                        id: set.id.clone(),
                        kind: set.kind,
                        agent: set.agent.clone(),
                        path: file.path.clone(),
                        number: i + 1,
                        line: hunk.new.start + 1,
                        start: set.start,
                        conflict: file.conflict,
                        sha,
                        digest: digest.finalize().into(),
                    });
                }
            }
        }
        Ok((rows, false))
    })
    .await?
}

pub(super) fn proof_hash(cwd: &Path, path: &str) -> Result<Option<String>> {
    Ok(files::read(cwd, path)?.map(|image| {
        let mut hash = Sha256::new();
        hash.update(image.mode.to_be_bytes());
        hash.update(image.text);
        hex::encode(hash.finalize())
    }))
}

/// Completed mission intervals only. Callers must match the attempt ID to
/// their own directory's cards; an interval is not authorship evidence.
pub(super) async fn proof_sets(home: &Path, project: &str, cwd: &Path) -> Result<Value> {
    let store = Store::load(&store_path(home, project)).await?;
    let sets = store
        .sets
        .iter()
        .filter(|set| set.kind == Kind::Mission && set.end.is_some() && set.cwd == cwd);
    Ok(Value::Array(
        sets.map(|set| {
            let mut summary = set.summary();
            summary["files"] = Value::Array(
                set.files
                    .iter()
                    .map(|file| {
                        let mut row = file.view(true, false);
                        if file.before != file.after
                            && let Some(image) = &file.after
                        {
                            row["digest"] = json!(hex::encode(Sha256::digest(&image.text)));
                        }
                        row
                    })
                    .collect(),
            );
            summary
        })
        .collect(),
    ))
}

async fn repo_lock(
    cwd: &Path,
    cancel: &CancellationToken,
) -> Result<(Repo, tokio::sync::OwnedMutexGuard<()>)> {
    let repo = Repo::open(cwd, cancel).await?;
    let lock = REPOS.lock(&repo.root.to_string_lossy()).await;
    ensure!(!cancel.is_cancelled(), "Request cancelled");
    Ok((repo, lock))
}

pub(super) async fn begin(
    home: &Path,
    project: &str,
    cwd: &str,
    agent_id: &str,
    files: &[String],
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let path = store_path(home, project);
    let _project = PROJECTS.lock(&path.to_string_lossy()).await;
    let mut store = Store::load(&path).await?;
    if store
        .sets
        .iter()
        .any(|s| s.kind == Kind::Mission && s.agent == agent_id)
    {
        return Ok(());
    }
    let cwd = Path::new(cwd);
    let cancel = CancellationToken::new();
    tokio::time::timeout(Duration::from_secs(15), async {
        let (repo, _gate) = repo_lock(cwd, &cancel).await?;
        let set = Set::capture(repo, cwd, agent_id, Kind::Mission, files, &cancel).await?;
        let id = store.append(set)?;
        store.save(&path, &id).await
    })
    .await?
}

pub(super) async fn finish(home: &Path, project: &str, agent_id: &str) -> Result<()> {
    let path = store_path(home, project);
    let _project = PROJECTS.lock(&path.to_string_lossy()).await;
    let mut store = Store::load(&path).await?;
    let Some(set) = store
        .sets
        .iter_mut()
        .find(|s| s.kind == Kind::Mission && s.agent == agent_id && s.end.is_none())
    else {
        return Ok(());
    };
    let id = set.id.clone();
    let _gate = REPOS.lock(&set.repo.root.to_string_lossy()).await;
    tokio::time::timeout(
        Duration::from_secs(15),
        set.finish(&CancellationToken::new()),
    )
    .await??;
    store.save(&path, &id).await
}

fn replay(set: &Set, page: &Value) -> Vec<Value> {
    let mut rows = Vec::new();
    for row in page["rows"].as_array().into_iter().flatten() {
        let Some(at) = text(row, "timestamp")
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.timestamp_millis())
        else {
            continue;
        };
        if at < set.start || set.end.is_some_and(|end| at > end) {
            continue;
        }
        let item = &row["item"];
        if item["type"] != "tool_call" {
            continue;
        }
        let detail = &item["detail"];
        let value=match text(detail,"type") {
            Some("shell")=>text(detail,"command").filter(|s|s.len()<=300 && !s.chars().any(char::is_control) && !super::memory::sensitive(s)).map(|s|json!({"at":at,"action":"shell","command":s,"exit":detail["exitCode"].as_i64()})),
            Some("edit"|"write"|"file_edit"|"file_write")=>text(detail,"filePath").and_then(|path|set.files.iter().find(|f|path==f.path || Path::new(path)==set.cwd.join(&f.path))).map(|f|json!({"at":at,"action":"edit","path":f.path})),
            _=>None,
        };
        if let Some(value) = value {
            rows.push(value);
        }
    }
    rows.sort_by_key(|v| v["at"].as_i64());
    rows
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
    let cwd = Path::new(required(agent, "cwd")?);
    let agent_id = required(agent, "id")?;
    let provider = required(agent, "provider")?;
    let action = required(input, "action")?;
    ensure!(
        input["blocks"].as_array().is_none_or(|v| v.len() <= 128)
            && input["files"]
                .as_array()
                .is_none_or(|v| v.len() <= MAX_FILES),
        "Selection too large"
    );
    let path = store_path(&app.home, project);
    let _project = PROJECTS.lock(&path.to_string_lossy()).await;
    let mut store = Store::load(&path).await?;
    let cancel = context.cancellation();
    let mut id = text(input, "id").unwrap_or_default().to_owned();
    let detail = text(input, "path");
    ensure!(id.len() <= 64, "Invalid capture ID");
    if action != "list" {
        ensure!(
            input["projectId"] == project
                && input["provider"] == provider
                && input["revision"] == store.revision,
            "Session or capture changed; refresh first"
        );
        if !matches!(action, "show" | "replay") {
            ensure!(
                input["confirmed"] == true
                    && context.allows("workspace.write")
                    && context.is_live(),
                "Explicit confirmation required"
            );
        }
    }
    match action {
        "list" => id.clear(),
        "start" | "preview" => {
            let (repo, _gate) = repo_lock(cwd, &cancel).await?;
            let set = if action == "preview" {
                let patches = blocks::parse(required(input, "patch")?)?;
                let paths = patches
                    .iter()
                    .map(|p| p.path.to_string())
                    .collect::<Vec<_>>();
                let mut set =
                    Set::capture(repo, cwd, agent_id, Kind::Proposal, &paths, &cancel).await?;
                for (file, patch) in set.files.iter_mut().zip(patches) {
                    let after = patch.apply(&file.before)?;
                    file.finalize(after, true);
                }
                set.end = Some(now());
                set
            } else {
                let paths: Vec<String> = serde_json::from_value(input["files"].clone())?;
                Set::capture(repo, cwd, agent_id, Kind::Manual, &paths, &cancel).await?
            };
            id = store.append(set)?;
            store.save(&path, &id).await?;
        }
        _ => {
            let i = store
                .sets
                .iter()
                .position(|s| s.cwd == cwd && s.id == id)
                .context("Capture not found in session directory")?;
            if matches!(action, "apply" | "restore" | "commit") {
                let path = required(input, "path")?;
                validate_path(path)?;
                ensure!(
                    !store.sets.iter().any(|s| s.end.is_none()
                        && s.files
                            .iter()
                            .any(|f| s.cwd.join(&f.path) == cwd.join(path))),
                    "An active capture owns this file"
                );
            }
            let set = &mut store.sets[i];
            if !matches!(action, "show" | "replay") {
                let _gate = REPOS.lock(&set.repo.root.to_string_lossy()).await;
                ensure!(
                    context.is_live() && !cancel.is_cancelled(),
                    "Request cancelled"
                );
                match action {
                    "forget" => {
                        ensure!(
                            set.end.is_some()
                                || set.kind != Kind::Mission
                                || manager
                                    .agent_snapshot(&set.agent)
                                    .await?
                                    .is_none_or(|a| !super::is_busy(&a)),
                            "Wait for the active worker"
                        );
                        store.sets.remove(i);
                        id.clear();
                    }
                    "finish" => {
                        ensure!(
                            set.kind == Kind::Manual && set.end.is_none(),
                            "Not an open manual capture"
                        );
                        set.finish(&cancel).await?;
                    }
                    _ => set.change(input, action, &cancel).await?,
                }
                store
                    .save(&path, &id)
                    .await
                    .context("Could not save history; inspect the checkout before retrying")?;
            }
        }
    }
    let summaries: Vec<_> = store
        .sets
        .iter()
        .rev()
        .filter(|s| s.cwd == cwd)
        .map(Set::summary)
        .collect();
    let mut response =
        json!({"projectId":project,"provider":provider,"revision":store.revision,"sets":summaries});
    if let Some(set) = store.sets.iter().find(|s| s.id == id && s.cwd == cwd) {
        let mut view = set.summary();
        view["files"] = Value::Array(
            set.files
                .iter()
                .map(|f| f.view(set.end.is_some(), detail == Some(f.path.as_str())))
                .collect(),
        );
        view["history"] = json!(set.history);
        if action == "replay" {
            manager.authorize(context.principal(), &set.agent).await?;
            let source = manager
                .agent_snapshot(&set.agent)
                .await?
                .context("Session no longer exists")?;
            ensure!(
                source["cwd"] == agent["cwd"] && source["workspaceId"] == agent["workspaceId"],
                "Session directory changed"
            );
            let page = manager
                .observe_timeline(&set.agent, &json!({"direction":"tail","limit":128}))
                .await?;
            view["replay"] = json!(replay(set, &page));
        }
        response["set"] = view;
    }
    Ok(response)
}
