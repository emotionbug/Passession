use super::{AppState, Choices, Kind, Store, delivery};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, path::Path, time::Duration};

const TASK_LIMIT: usize = 32;
const PAGE: usize = 50;

fn repository(remote: &str) -> Option<String> {
    let path = [
        "https://github.com/",
        "git@github.com:",
        "ssh://git@github.com/",
        "ssh://git@ssh.github.com:443/",
    ]
    .into_iter()
    .find_map(|prefix| remote.strip_prefix(prefix))?;
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    if owner.len() > 39
        || name.len() > 100
        || [owner, name].iter().any(|part| {
            matches!(*part, "" | "." | "..")
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
    {
        return None;
    }
    Some(path.to_ascii_lowercase())
}

pub(super) async fn origin(app: &AppState, cwd: &str) -> Option<String> {
    let bytes = crate::git::command::checked(
        Path::new(cwd),
        &["remote".into(), "get-url".into(), "origin".into()],
        &BTreeMap::new(),
        app.cancel.child_token(),
        4096,
        Duration::from_secs(4),
    )
    .await
    .ok()?;
    repository(std::str::from_utf8(&bytes).ok()?.trim())
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Inbox {
    since: BTreeMap<Kind, i64>,
    // Kept separately: dismissing a task must not revive it on the next fetch.
    cursors: BTreeMap<Feed, Cursor>,
    pub(super) tasks: Vec<Task>,
    pub(super) last: Option<Poll>,
}

#[derive(Default, Serialize, Deserialize)]
struct Cursor {
    through: i64,
    recent: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Poll {
    at: i64,
    status: PollStatus,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum PollStatus {
    Ready,
    Failed,
    OriginChanged,
    Limited,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Task {
    id: String,
    kind: Kind,
    at: i64,
    repository: String,
    number: u64,
    comment: Option<u64>,
}

impl Inbox {
    pub(super) fn configure(&mut self, old: &Choices, new: &Choices, now: i64) {
        if old.repository != new.repository {
            self.last = None;
            self.since.clear();
            self.cursors.clear();
        }
        self.since.retain(|kind, _| new.watch.contains(kind));
        for kind in &new.watch {
            self.since.entry(*kind).or_insert(now);
        }
        if new.watch.is_empty() {
            self.last = None;
        }
    }

    pub(super) fn dismiss(&mut self, id: &str) -> Result<()> {
        let index = self
            .tasks
            .iter()
            .position(|task| task.id == id)
            .context("Task unavailable")?;
        self.tasks.remove(index);
        Ok(())
    }

    fn ingest(&mut self, feed: Feed, tasks: &[Task], added: &mut BTreeMap<Kind, i64>) -> bool {
        let cursor = self.cursors.entry(feed).or_default();
        let since = self.since[&feed.kind()];
        let through = cursor.through;
        let mut limited = false;
        for task in tasks {
            if task.at <= since || task.at < through || cursor.recent.contains(&task.id) {
                continue;
            }
            cursor.through = cursor.through.max(task.at);
            cursor.recent.push(task.id.clone());
            let newest = added.entry(task.kind).or_default();
            *newest = (*newest).max(task.at);
            self.tasks.push(task.clone());
        }
        if cursor.recent.len() > PAGE * 3 {
            cursor.recent.drain(..cursor.recent.len() - PAGE * 3);
        }
        self.tasks.sort_by_key(|task| std::cmp::Reverse(task.at));
        if self.tasks.len() > TASK_LIMIT {
            self.tasks.truncate(TASK_LIMIT);
            limited = true;
        }
        limited
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
enum Feed {
    Issues,
    Actions,
    Reviews,
    Discussion,
}

impl Feed {
    fn kind(self) -> Kind {
        match self {
            Self::Issues => Kind::Issue,
            Self::Actions => Kind::FailedCi,
            Self::Reviews | Self::Discussion => Kind::Comment,
        }
    }

    fn endpoint(self) -> &'static str {
        match self {
            Self::Issues => "issues?state=all&sort=created&direction=desc",
            Self::Actions => "actions/runs?status=failure",
            Self::Reviews => "pulls/comments?sort=created&direction=desc",
            Self::Discussion => "issues/comments?sort=created&direction=desc",
        }
    }

    fn task(self, repo: &str, row: &Value) -> Option<Task> {
        let id = row["id"].as_u64()?;
        let (number, comment, key) = match self {
            Self::Issues if row["pull_request"].is_null() => {
                (row["number"].as_u64()?, None, format!("issue:{id}"))
            }
            Self::Actions if row["conclusion"] == "failure" => {
                let attempt = row["run_attempt"].as_u64()?;
                (id, None, format!("run:{id}:{attempt}"))
            }
            Self::Discussion | Self::Reviews => {
                // The issues comments endpoint also returns ordinary issue comments.
                let html = row["html_url"].as_str()?.to_ascii_lowercase();
                let path = html.strip_prefix(&format!("https://github.com/{repo}/pull/"))?;
                let number = path.split_once('#')?.0.parse().ok()?;
                let prefix = if self == Self::Discussion {
                    "discussion"
                } else {
                    "review"
                };
                (number, Some(id), format!("{prefix}:{id}"))
            }
            _ => return None,
        };
        let timestamp = if self == Self::Actions {
            "updated_at"
        } else {
            "created_at"
        };
        let at = DateTime::parse_from_rfc3339(row[timestamp].as_str()?)
            .ok()?
            .timestamp_millis();
        Some(Task {
            id: key,
            kind: self.kind(),
            at,
            repository: repo.into(),
            number,
            comment,
        })
    }

    async fn fetch(
        self,
        client: &reqwest::Client,
        repo: &str,
        token: Option<&str>,
    ) -> Result<Vec<Task>> {
        let mut request = client.get(format!(
            "https://api.github.com/repos/{repo}/{}&per_page={PAGE}",
            self.endpoint()
        ));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let mut response = request.send().await?;
        ensure!(response.status().is_success(), "GitHub feed unavailable");
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                body.len() + chunk.len() <= 4 * 1024 * 1024,
                "GitHub feed too large"
            );
            body.extend_from_slice(&chunk);
        }
        let payload: Value = serde_json::from_slice(&body)?;
        let rows = if self == Self::Actions {
            &payload["workflow_runs"]
        } else {
            &payload
        };
        let rows = rows.as_array().context("Invalid GitHub feed")?;
        Ok(rows
            .iter()
            .take(PAGE)
            .filter_map(|row| self.task(repo, row))
            .collect())
    }
}

pub(super) async fn poll(app: &AppState) -> Result<()> {
    let runtime = &app.agents.notifications.signals;
    let snapshot = {
        let _guard = runtime.gate.lock().await;
        Store::load(app).await?
    };
    if snapshot.rules.is_empty() {
        return Ok(());
    }
    let mut connection = None;
    let mut pages = BTreeMap::new();
    for (id, rule) in snapshot.rules {
        if app.transport.identity()["serverId"] != rule.scope.server {
            continue;
        }
        let now = Utc::now().timestamp_millis();
        if rule
            .github
            .last
            .as_ref()
            .is_some_and(|poll| now - poll.at < 300_000)
        {
            continue;
        }
        if !rule.scope.active(app, &id).await? {
            // A temporarily unavailable workspace must not erase settings or tasks.
            if app
                .agents
                .agent_snapshot(&id)
                .await?
                .is_some_and(|a| a["archivedAt"].is_null())
            {
                continue;
            }
            let _guard = runtime.gate.lock().await;
            let mut store = Store::load(app).await?;
            if store
                .rules
                .get(&id)
                .is_some_and(|r| r.revision == rule.revision)
            {
                store.rules.remove(&id);
                store.save(app).await?;
            }
            continue;
        }
        let Some(repo) = rule.choices.repository.as_deref() else {
            continue;
        };
        let matches = origin(app, &rule.scope.cwd).await.as_deref() == Some(repo);
        let feeds = [Feed::Issues, Feed::Actions, Feed::Reviews, Feed::Discussion]
            .into_iter()
            .filter(|feed| matches && rule.choices.watch.contains(&feed.kind()));
        // A busy host still reads each repository feed only once per tick.
        let repository = pages.entry(repo.to_owned()).or_insert_with(BTreeMap::new);
        for feed in feeds.clone() {
            if let std::collections::btree_map::Entry::Vacant(entry) = repository.entry(feed) {
                if connection.is_none() {
                    connection =
                        Some((delivery::client()?, delivery::Destinations::read(app).await));
                }
                let (client, destinations) = connection.as_ref().unwrap();
                entry.insert(
                    feed.fetch(client, repo, destinations.github_token.as_deref())
                        .await
                        .ok(),
                );
            }
        }
        if matches
            && (!rule.scope.active(app, &id).await?
                || origin(app, &rule.scope.cwd).await.as_deref() != Some(repo))
        {
            continue;
        }
        let _guard = runtime.gate.lock().await;
        let mut store = Store::load(app).await?;
        let Some(current) = store
            .rules
            .get_mut(&id)
            .filter(|r| r.revision == rule.revision)
        else {
            continue;
        };
        // Merge into the latest inbox so a dismissal during network I/O wins.
        let mut status = if matches {
            PollStatus::Ready
        } else {
            PollStatus::OriginChanged
        };
        let mut added = BTreeMap::new();
        for feed in feeds {
            match &repository[&feed] {
                Some(tasks) => {
                    if current.github.ingest(feed, tasks, &mut added)
                        && matches!(status, PollStatus::Ready)
                    {
                        status = PollStatus::Limited;
                    }
                }
                None => status = PollStatus::Failed,
            }
        }
        current.github.last = Some(Poll { at: now, status });
        store.save(app).await?;
        for (kind, event_at) in added {
            if event_at > rule.enabled && rule.choices.notify.contains(&kind) {
                runtime.enqueue(
                    &id,
                    &rule.scope.workspace,
                    kind,
                    Utc::now().timestamp_millis(),
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_matching_git_origins_and_pr_comments_are_accepted() {
        assert_eq!(
            repository("git@github.com:Org/Repo.git").as_deref(),
            Some("org/repo")
        );
        for remote in [
            "https://token@github.com/o/r",
            "https://github.com/o/..",
            "https://github.com/o/r?x",
        ] {
            assert!(repository(remote).is_none());
        }
        let mut row = json!({"id":2, "created_at":"2026-01-02T12:00:00Z",
            "body":"private text", "html_url":"https://github.com/org/repo/issues/4#issuecomment-2"});
        assert!(Feed::Discussion.task("org/repo", &row).is_none());
        row["html_url"] = json!("https://github.com/Org/Repo/pull/4#issuecomment-2");
        assert!(Feed::Discussion.task("other/repo", &row).is_none());
        let task = Feed::Discussion.task("org/repo", &row).unwrap();
        assert_eq!(task.number, 4);
        let saved = serde_json::to_string(&task).unwrap();
        assert!(!saved.contains("private text") && !saved.contains("https://"));
    }

    #[test]
    fn startup_and_dismissed_events_are_not_replayed_but_reruns_are_distinct() {
        let mut row = json!({"id":1, "run_attempt":1,"conclusion":"failure", "updated_at":"2026-01-02T12:00:00Z"});
        let first = Feed::Actions.task("org/repo", &row).unwrap();
        let mut inbox = Inbox::default();
        let mut added = BTreeMap::new();
        inbox.since.insert(Kind::FailedCi, first.at);
        inbox.ingest(Feed::Actions, &[first], &mut added);
        assert!(added.is_empty());
        row["updated_at"] = json!("2026-01-02T12:02:00Z");
        row["run_attempt"] = json!(2);
        let second = Feed::Actions.task("org/repo", &row).unwrap();
        inbox.ingest(Feed::Actions, std::slice::from_ref(&second), &mut added);
        inbox.dismiss(&second.id).unwrap();
        added.clear();
        let mut restored: Inbox =
            serde_json::from_slice(&serde_json::to_vec(&inbox).unwrap()).unwrap();
        restored.ingest(Feed::Actions, &[second], &mut added);
        assert!(restored.tasks.is_empty());
        assert!(added.is_empty());
    }
}
