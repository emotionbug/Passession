//! Correlate a fresh Git patch with completed, retained tool calls. No provider
//! preparation, content, prompts or tool arguments cross the response boundary.
use super::{AgentManager, required, storage, text};
use crate::{git, transport::RequestContext};
use anyhow::{Context, Result, anyhow, ensure};
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::LazyLock,
};

const WORKERS: usize = 48;
const FILES: usize = 512;
const RANGES: usize = 4096;
const HISTORY_ROWS: usize = 128;
const MARKS: usize = 1024;
static LOCKS: LazyLock<storage::KeyLocks> = LazyLock::new(storage::KeyLocks::default);

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map_or(&[], Vec::as_slice)
}

fn seconds(value: &Value, field: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(text(value, field)?)
        .ok()
        .map(|t| t.timestamp())
}

#[derive(Deserialize, Serialize)]
struct Mark {
    revision: String,
    at: String,
}

type Reviews = BTreeMap<String, Mark>;

async fn reviews(path: &Path) -> Result<Reviews> {
    match tokio::fs::metadata(path).await {
        Ok(meta) => ensure!(meta.len() <= 512 * 1024, "Review index too large"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Reviews::new()),
        Err(e) => return Err(e.into()),
    }
    let saved: Reviews = serde_json::from_slice(&tokio::fs::read(path).await?)?;
    ensure!(saved.len() <= MARKS, "Review index too large");
    Ok(saved)
}

// Git's display projection omits final-newline markers. Include the file's
// observed size and modification stamp so that those edits reopen review too.
async fn revision(root: &Path, file: &Value) -> Result<String> {
    let path = required(file, "path")?;
    git::command::safe_path(path)?;
    let stamp = if file["isDeleted"] == true {
        None
    } else {
        let meta = tokio::fs::symlink_metadata(root.join(path)).await?;
        Some((meta.len(), meta.modified()?))
    };
    Ok(digest(&serde_json::to_vec(&(file, stamp))?))
}

fn mark(reviews: &mut Reviews, input: &Value, key: String, revision: &str) -> Result<()> {
    ensure!(
        !revision.is_empty() && text(input, "revision") == Some(revision),
        "The patch changed. Refresh before marking it reviewed."
    );
    let previous = reviews.get(&key).map(|m| m.at.as_str());
    ensure!(
        previous == text(input, "lastReview"),
        "Review changed. Refresh first."
    );
    if input["action"] == "unreview" {
        ensure!(
            reviews.get(&key).is_some_and(|m| m.revision == revision),
            "Patch was not reviewed"
        );
        reviews.remove(&key);
    } else {
        if previous.is_none() && reviews.len() == MARKS {
            let oldest = reviews.iter().min_by_key(|(_, m)| &m.at).unwrap().0.clone();
            reviews.remove(&oldest);
        }
        reviews.insert(
            key,
            Mark {
                revision: revision.to_owned(),
                at: super::timeline::now(),
            },
        );
    }
    Ok(())
}

// Worker bits only live for this read; the response uses indices into `workers`.
fn indices(mask: u64) -> Vec<usize> {
    (0..WORKERS).filter(|i| mask & (1u64 << i) != 0).collect()
}

struct Line<'a> {
    added: bool,
    number: u64,
    body: &'a str,
    matches: u64,
    // A subsequent worker can replace a line without retaining its content.
    // Those touches indicate possible overlap, not authorship of the result.
    positions: u64,
}

struct Patch<'a> {
    file: &'a Value,
    lines: Vec<Line<'a>>,
    positions: HashMap<(bool, u64), usize>,
    unique: HashMap<(bool, &'a str), Option<usize>>,
    touched: u64,
}

impl<'a> Patch<'a> {
    fn new(file: &'a Value) -> Self {
        let mut patch = Self {
            file,
            lines: Vec::new(),
            positions: HashMap::new(),
            unique: HashMap::new(),
            touched: 0,
        };
        for hunk in array(file, "hunks") {
            let mut old = hunk["oldStart"].as_u64().unwrap_or(0);
            let mut new = hunk["newStart"].as_u64().unwrap_or(0);
            for row in array(hunk, "lines") {
                let added = match text(row, "type") {
                    Some("add") => true,
                    Some("remove") => false,
                    Some("context") => {
                        old += 1;
                        new += 1;
                        continue;
                    }
                    _ => continue,
                };
                let number = if added { new } else { old };
                let body = text(row, "content")
                    .unwrap_or_default()
                    .trim_end_matches('\r');
                let index = patch.lines.len();
                patch.positions.insert((added, number), index);
                patch
                    .unique
                    .entry((added, body))
                    .and_modify(|v| *v = None)
                    .or_insert(Some(index));
                patch.lines.push(Line {
                    added,
                    number,
                    body,
                    matches: 0,
                    positions: 0,
                });
                if added { new += 1 } else { old += 1 }
            }
        }
        patch
    }

    fn record(&mut self, worker: u64, added: bool, number: Option<u64>, body: &str) {
        let index = if let Some(number) = number {
            self.positions.get(&(added, number)).copied()
        } else if body
            .trim()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .nth(2)
            .is_some()
        {
            // String replacements lack offsets. Repeated lines and punctuation
            // alone cannot establish which change a replacement corresponds to.
            self.unique.get(&(added, body)).copied().flatten()
        } else {
            None
        };
        if let Some(line) = index.and_then(|i| self.lines.get_mut(i)) {
            if number.is_some() {
                line.positions |= worker;
            }
            if line.body == body && !body.trim().is_empty() {
                line.matches |= worker;
            }
        }
    }

    fn replacement(&mut self, worker: u64, detail: &Value) {
        let old = text(detail, "oldString").unwrap_or_default();
        let new = text(detail, "newString").unwrap_or_default();
        if old == new {
            return;
        }
        // Whole-file before/after snapshots contain unchanged lines too.
        // Only unmatched occurrences can be evidence for a replacement.
        let mut counts = HashMap::<&str, (usize, usize)>::new();
        for line in old.lines() {
            counts.entry(line).or_default().0 += 1;
        }
        for line in new.lines() {
            counts.entry(line).or_default().1 += 1;
        }
        for (body, (before, after)) in counts {
            if (before, after) == (0, 1) || (before, after) == (1, 0) {
                self.record(worker, after == 1, None, body);
            }
        }
    }

    fn write(&mut self, worker: u64, content: &str) {
        // An overwrite may carry forward another worker's changes. Claim a
        // creation only when the full added file agrees, including line count.
        if self.file["isNew"] == true
            && content
                .lines()
                .eq(self.lines.iter().filter(|l| l.added).map(|l| l.body))
        {
            for line in &mut self.lines {
                if line.added {
                    line.matches |= worker;
                }
            }
        }
    }

    fn summary(&self, budget: &mut usize, partial: &mut bool) -> Value {
        let mut ranges = Vec::new();
        let mut workers = 0;
        let mut unknown = self.lines.is_empty();
        let mut overlap = false;
        let mut truncated = false;
        let mut start = 0;
        while start < self.lines.len() {
            let line = &self.lines[start];
            workers |= line.matches;
            unknown |= line.matches == 0;
            let competing = line.positions & !line.matches;
            overlap |= line.matches != 0 && (line.matches.count_ones() > 1 || competing != 0);
            let mut end = start;
            while let Some(next) = self.lines.get(end + 1)
                && next.added == line.added
                && next.matches == line.matches
                && next.positions & !next.matches == competing
                && next.number == self.lines[end].number + 1
            {
                end += 1;
            }
            if *budget == 0 {
                *partial = true;
                truncated = true;
            } else {
                *budget -= 1;
                let mut range = json!({"added":line.added, "start":line.number,
                    "end":self.lines[end].number, "workers":indices(line.matches)});
                if line.matches != 0 && competing != 0 {
                    range["competing"] = json!(indices(competing));
                }
                ranges.push(range);
            }
            start = end + 1;
        }
        json!({"path":self.file["path"], "added":self.file["additions"], "removed":self.file["deletions"],
            "deleted":self.file["isDeleted"] == true, "workers":indices(workers), "unknown":unknown,
            "touched":indices(self.touched & !workers), "overlap":overlap, "ranges":ranges,
            "truncated":truncated})
    }
}

struct Evidence<'a> {
    paths: HashMap<PathBuf, usize>,
    patches: Vec<Patch<'a>>,
}

impl<'a> Evidence<'a> {
    fn new(root: &Path, files: &'a [Value]) -> Self {
        let paths = files
            .iter()
            .enumerate()
            .filter_map(|(index, file)| Some((root.join(text(file, "path")?), index)))
            .collect();
        Self {
            paths,
            patches: files.iter().map(Patch::new).collect(),
        }
    }

    fn file(&self, cwd: &Path, path: &str) -> Option<usize> {
        // No basename fallback. Paths from provider history are lookup keys,
        // never arguments to a filesystem read or a Git command.
        self.paths.get(&cwd.join(path)).copied()
    }

    fn tool(&mut self, cwd: &Path, worker: u64, item: &Value) {
        let detail = &item["detail"];
        if item["type"] != "tool_call"
            || item["status"] != "completed"
            || !item["error"].is_null()
            || !matches!(text(detail, "type"), Some("edit" | "write"))
        {
            return;
        }
        let Some(path) = text(detail, "filePath") else {
            return;
        };
        let primary = self.file(cwd, path);
        if let Some(i) = primary {
            self.patches[i].touched |= worker;
        }
        if detail["type"] == "write" {
            if let (Some(i), Some(content)) = (primary, text(detail, "content")) {
                self.patches[i].write(worker, content);
            }
            return;
        }
        let extra = array(&item["metadata"], "additionalEditPaths");
        for path in extra.iter().filter_map(Value::as_str) {
            if let Some(i) = self.file(cwd, path) {
                self.patches[i].touched |= worker;
            }
        }
        let Some(diff) = text(detail, "unifiedDiff").filter(|d| !d.is_empty()) else {
            if extra.is_empty()
                && let Some(i) = primary
            {
                self.patches[i].replacement(worker, detail);
            }
            return;
        };
        // OMP 19.5 per-file sections and numbered rows; Codex / Claude
        // unified hunks use separate old and new line counters.
        let mut active = if extra.is_empty() { primary } else { None };
        let mut counters = None;
        let mut git_header = false;
        for row in diff.lines() {
            if row.starts_with("diff --git ") {
                if git_header {
                    break;
                }
                git_header = true;
                continue;
            }
            if let Some(header) = row.strip_prefix("@@ ") {
                counters = hunk_start(header);
                if counters.is_none() {
                    active = header.strip_suffix(" @@").and_then(|name| {
                        (name == path || extra.iter().any(|v| v == name))
                            .then(|| self.file(cwd, name))
                            .flatten()
                    });
                }
                continue;
            }
            let Some(i) = active else { continue };
            let Some(&sign) = row.as_bytes().first() else {
                continue;
            };
            if let Some((old, new)) = &mut counters {
                match sign {
                    b'+' => {
                        self.patches[i].record(worker, true, Some(*new), &row[1..]);
                        *new = new.saturating_add(1);
                    }
                    b'-' => {
                        self.patches[i].record(worker, false, Some(*old), &row[1..]);
                        *old = old.saturating_add(1);
                    }
                    b' ' => {
                        *old = old.saturating_add(1);
                        *new = new.saturating_add(1);
                    }
                    _ => {}
                }
            } else if matches!(sign, b'+' | b'-')
                && let Some((n, body)) = row[1..].split_once('|')
                && let Ok(number) = n.trim().parse::<u64>()
            {
                self.patches[i].record(worker, sign == b'+', Some(number), body);
            }
        }
    }
}

fn hunk_start(header: &str) -> Option<(u64, u64)> {
    let mut fields = header.split_ascii_whitespace();
    let old = fields
        .next()?
        .strip_prefix('-')?
        .split(',')
        .next()?
        .parse()
        .ok()?;
    let new = fields
        .next()?
        .strip_prefix('+')?
        .split(',')
        .next()?
        .parse()
        .ok()?;
    (fields.next()? == "@@").then_some((old, new))
}

// Fetch the persisted page directly: `subagent_timeline` also prepares the
// provider-native body, which a read-only attribution request must not do.
async fn child_page(
    manager: &AgentManager,
    parent: &str,
    id: &str,
    options: &Value,
) -> Result<Value> {
    let store = manager.subagent_store.clone();
    let root = manager.app()?.home.join("agent-subagents");
    let (parent, id, options) = (parent.to_owned(), id.to_owned(), options.clone());
    tokio::task::spawn_blocking(move || {
        store
            .lock()
            .map_err(|_| anyhow!("Subagent lock poisoned"))?
            .fetch_persisted(&root, &parent, &id, &options)
    })
    .await?
}

async fn collect(
    manager: &AgentManager,
    agent: &Value,
    evidence: &mut Evidence<'_>,
    until: Option<i64>,
    partial: &mut bool,
) -> Result<Vec<Value>> {
    let mut sessions = manager
        .list_workspace_snapshots(required(agent, "workspaceId")?)
        .await?;
    sessions
        .retain(|s| s["internal"] != true && s["archivedAt"].is_null() && s["cwd"] == agent["cwd"]);
    sessions.sort_by_key(|s| (s["id"] != agent["id"], Reverse(seconds(s, "updatedAt"))));
    let mut workers = Vec::new();
    let options = json!({"direction":"tail", "limit":HISTORY_ROWS});
    let mut sources = Vec::new();
    for session in &sessions {
        if sources.len() == WORKERS {
            *partial = true;
            break;
        }
        sources.push((session, None));
    }
    for session in sessions.iter().take(WORKERS) {
        if sources.len() == WORKERS {
            *partial = true;
            break;
        }
        let Ok(mut children) = manager.subagents(required(session, "id")?).await else {
            *partial = true;
            continue;
        };
        children.sort_by_key(|s| Reverse(seconds(s, "updatedAt")));
        for child in children {
            if sources.len() == WORKERS {
                *partial = true;
                break;
            }
            sources.push((session, Some(child)));
        }
    }
    for (session, child) in sources {
        let parent = required(session, "id")?;
        let source = child.as_ref().unwrap_or(session);
        let id = required(source, "id")?;
        let cwd = text(source, "cwd")
            .filter(|v| !v.is_empty())
            .unwrap_or(required(session, "cwd")?);
        if id.len() > 512 || parent.len() > 512 || cwd.len() > 4096 {
            *partial = true;
            continue;
        }
        let page = if child.is_some() {
            child_page(manager, parent, id, &options).await
        } else {
            manager.observe_timeline(parent, &options).await
        };
        let Ok(page) = page else {
            *partial = true;
            continue;
        };
        *partial |=
            page["hasOlder"] == true || (child.is_some() && array(&page, "rows").is_empty());
        let worker = 1u64 << workers.len();
        for row in array(&page, "rows") {
            if until.is_some_and(|end| seconds(row, "timestamp").is_none_or(|time| time > end)) {
                continue;
            }
            evidence.tool(Path::new(cwd), worker, &row["item"]);
        }
        if evidence
            .patches
            .iter()
            .any(|patch| patch.touched & worker != 0)
        {
            let title = text(source, "title")
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(id);
            workers.push(json!({"agentId":parent, "childId":child.as_ref().map(|_| id), "cwd":cwd,
                "title":title.chars().take(96).collect::<String>(),
                "provider":text(session, "provider").unwrap_or_default().chars().take(48).collect::<String>()}));
        }
    }
    Ok(workers)
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    _workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let action = required(input, "action")?;
    ensure!(
        matches!(action, "list" | "review" | "unreview"),
        "Unknown attribution action"
    );
    let write = action != "list";
    let sha = text(input, "sha");
    ensure!(
        !write || (sha.is_none() && context.allows("workspace.write")),
        "Review not permitted"
    );
    let app = manager.app()?;
    let env = app.config.environment();
    let cancel = context.cancellation();
    let cwd = Path::new(required(agent, "cwd")?);
    let root = git::command::require_worktree_root(cwd, &env, cancel.clone()).await?;
    let key = digest(required(agent, "workspaceId")?.as_bytes());
    let path = app
        .home
        .join("agent-attribution")
        .join(format!("{key}.json"));
    let guard = LOCKS.lock(&key).await;
    // Deliberately bypass the short-lived diff cache when validating a mark.
    let (files, until) = if let Some(sha) = sha {
        let commit = git::diff::commit(&root, sha, &env, cancel.clone()).await?;
        let full = required(&commit["commit"], "sha")?;
        let until = seconds(&commit["commit"], "committerDate").context("Missing commit date")?;
        let file = required(input, "path")?;
        ensure!(file.len() <= 4096, "Path too long");
        let patch = git::diff::commit_file(&root, full, file, &env, cancel.clone())
            .await?
            .context("No text patch for this commit file")?;
        (vec![patch], Some(until))
    } else {
        let mut result =
            git::diff::read(&root, &json!({"mode":"uncommitted"}), &env, cancel.clone()).await?;
        ensure!(
            result["error"].is_null(),
            "{}",
            text(&result["error"], "message").unwrap_or("Git diff failed")
        );
        let files = result["files"]
            .as_array_mut()
            .context("Missing Git patch")?;
        ensure!(
            files.len() <= FILES,
            "More than {FILES} files changed. Narrow the checkout changes first."
        );
        (std::mem::take(files), None)
    };
    let mut saved = if sha.is_some() {
        Reviews::new()
    } else {
        reviews(&path).await?
    };
    if write {
        let selected = required(input, "path")?;
        let file = files
            .iter()
            .find(|f| text(f, "path") == Some(selected))
            .filter(|f| f["status"] == "ok" && !array(f, "hunks").is_empty())
            .context("Patch unavailable. Refresh before reviewing.")?;
        let current = revision(&root, file).await?;
        mark(&mut saved, input, digest(selected.as_bytes()), &current)?;
        ensure!(
            context.is_live() && !cancel.is_cancelled(),
            "Review cancelled"
        );
        storage::atomic_bytes(&path, &serde_json::to_vec(&saved)?).await?;
        return Ok(json!({"path":selected}));
    }
    drop(guard);
    let mut evidence = Evidence::new(&root, &files);
    let mut partial = false;
    let workers = if files.is_empty() {
        Vec::new()
    } else {
        collect(manager, agent, &mut evidence, until, &mut partial).await?
    };
    let mut budget = RANGES;
    let mut summaries = Vec::with_capacity(files.len());
    for patch in &evidence.patches {
        let file = required(patch.file, "path")?;
        ensure!(file.len() <= 4096, "Path too long");
        let mut row = patch.summary(&mut budget, &mut partial);
        if sha.is_none()
            && patch.file["status"] == "ok"
            && !patch.lines.is_empty()
            && row["truncated"] != true
        {
            let revision = revision(&root, patch.file).await?;
            let key = digest(file.as_bytes());
            if let Some(mark) = saved.get(&key) {
                row["lastReview"] = json!(mark.at);
                row["reviewed"] = json!(mark.revision == revision);
            }
            row["revision"] = Value::String(revision);
        }
        summaries.push(row);
    }
    let mut result =
        json!({"root":root, "partial":partial, "canReview":context.allows("workspace.write")});
    result["workers"] = Value::Array(workers);
    result["files"] = Value::Array(summaries);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, old: &str, new: &str) -> Value {
        json!({"path":path,"hunks":[{"oldStart":2, "newStart":6, "lines":[
            {"type":"context","content":"prefix"},
            {"type":"remove","content":old},
            {"type":"add","content":new},
            {"type":"add","content":"outside"}
        ]}]})
    }

    fn edit(path: &str, diff: &str) -> Value {
        json!({"type":"tool_call","status":"completed","detail":{
            "type":"edit","filePath":path,"unifiedDiff":diff}})
    }

    #[test]
    fn attribution_omp_numbered_sections_do_not_bleed_across_files() {
        let root = Path::new("repo");
        let files = [change("x/a", "old", "ONE"), change("x/b", "old", "TWO")];
        let mut evidence = Evidence::new(root, &files);
        let mut item = edit(
            "a",
            "@@ a @@\n-3|old\n+7|ONE\n@@ b @@\n-3|old\n+7|TWO\n@@ c @@\n+8|outside",
        );
        item["metadata"] = json!({"additionalEditPaths":["b"]});
        evidence.tool(&root.join("x"), 1, &item);
        evidence.tool(root, 2, &edit("a", "+8|outside"));
        item["status"] = json!("failed");
        evidence.tool(&root.join("x"), 4, &item);
        for patch in &evidence.patches {
            assert_eq!(patch.touched, 1);
            assert_eq!(patch.lines[0].matches, 1);
            assert_eq!(patch.lines[1].matches, 1);
            assert_eq!(patch.lines[2].matches, 0);
        }
    }

    #[test]
    fn attribution_unified_and_replacement_evidence_preserves_overlap_and_unknowns() {
        let root = Path::new("repo");
        let files = [change("a", "before", "after")];
        let mut evidence = Evidence::new(root, &files);
        evidence.tool(
            root,
            1,
            &edit("a", "@@ -2,2 +6,2 @@\n prefix\n-before\n+after"),
        );
        evidence.tool(root, 2, &json!({"type":"tool_call","status":"completed",
            "detail":{"type":"edit","filePath":"a","oldString":"outside","newString":"after\noutside"}}));
        evidence.tool(root, 4, &edit("a", "+7|other\n+9|outside"));
        let mut budget = 20;
        let mut partial = false;
        let row = evidence.patches[0].summary(&mut budget, &mut partial);
        assert_eq!(row["workers"], json!([0, 1]));
        assert_eq!(row["touched"], json!([2]));
        assert_eq!(row["overlap"], true);
        assert_eq!(row["ranges"][0]["workers"], json!([0]));
        assert_eq!(row["ranges"][1]["workers"], json!([0, 1]));
        assert_eq!(row["ranges"][2]["workers"], json!([]));
        assert_eq!(row["unknown"], true);
        assert!(!row.to_string().contains("outside"));
    }

    #[test]
    fn attribution_overwritten_numbered_edit_warns_without_crediting_displaced_worker() {
        let root = Path::new("repo");
        let files = [change("a", "before", "final")];
        let mut evidence = Evidence::new(root, &files);
        evidence.tool(root, 1, &edit("a", "+7|intermediate"));
        evidence.tool(root, 2, &edit("a", "+7|final"));
        let mut budget = 20;
        let mut partial = false;
        let row = evidence.patches[0].summary(&mut budget, &mut partial);
        assert_eq!(row["overlap"], true);
        assert_eq!(row["workers"], json!([1]));
        assert_eq!(row["ranges"][1]["competing"], json!([0]));
    }

    #[test]
    fn attribution_repeated_lines_and_overwrites_do_not_claim_external_changes() {
        let files = [change("a", "before", "outside")];
        let mut evidence = Evidence::new(Path::new("repo"), &files);
        let patch = &mut evidence.patches[0];
        patch.replacement(1, &json!({"newString":"outside"}));
        patch.write(2, "outside\noutside\n");
        assert!(patch.lines.iter().all(|l| l.matches == 0));
    }

    #[test]
    fn attribution_review_rejects_stale_content_and_cross_client_replays() {
        let mut saved = Reviews::new();
        let mut input = json!({"action":"review","revision":"v1"});
        assert!(mark(&mut saved, &input, "a".into(), "v2").is_err());
        mark(&mut saved, &input, "a".into(), "v1").unwrap();
        mark(&mut saved, &input, "b".into(), "v1").unwrap();
        input["action"] = json!("unreview");
        assert!(mark(&mut saved, &input, "a".into(), "v1").is_err());
        input["lastReview"] = json!(saved["a"].at);
        mark(&mut saved, &input, "a".into(), "v1").unwrap();
        assert!(!saved.contains_key("a"));
        assert_eq!(saved["b"].revision, "v1");
    }
}
