//! Release operations are separate, one-shot decisions. A reviewed draft is never a command.

mod github;
mod workflow;

use super::AgentManager;
use crate::{git::command, transport::RequestContext};
use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const NATIVE_REPO: &str = "emotionbug/Passession";
const MAX_FILES: usize = 80;
const PREVIEW_TTL: Duration = Duration::from_secs(180);

#[derive(Default)]
pub(super) struct Service {
    state: Mutex<Approvals>,
}

#[derive(Default)]
struct Approvals {
    reviews: VecDeque<Review>,
    submissions: Vec<Submission>,
}

struct Review {
    token: String,
    owner: String,
    created: Instant,
    preview: Option<Preview>,
}

struct Preview {
    request: Value,
    plan: Value,
}

struct Submission {
    token: String,
    root: PathBuf,
    repo: Option<String>,
    effect: Option<Value>,
    finished: Option<Instant>,
}

// Git ref updates and selected commits have observable postconditions. A POST can
// have succeeded even when no response arrived or GitHub still shows the old run.
fn post_identity(plan: &Value) -> Option<Value> {
    let details = &plan["details"];
    match plan["kind"].as_str()? {
        "retry" => Some(json!(["retry", details["id"], details["attempt"]])),
        "dispatch" => Some(json!(["dispatch", details["workflow"], details["body"]])),
        "publish" => Some(json!(["publish", details["tag_name"]])),
        _ => None,
    }
}

impl Approvals {
    fn check(&mut self, token: &str, plan: &Value) -> Result<usize> {
        let index = self
            .reviews
            .iter()
            .position(|r| r.token == token)
            .context("Release preview superseded; refresh and review again")?;
        let created = self.reviews[index].created;
        ensure!(
            created.elapsed() < PREVIEW_TTL,
            "Release preview expired; preview again"
        );
        self.submissions
            .retain(|s| s.finished.is_none_or(|t| t.elapsed() < PREVIEW_TTL));
        let root = Path::new(required(plan, "root")?);
        let repo = plan["repo"].as_str();
        let effect = std::cell::LazyCell::new(|| post_identity(plan));
        for s in &self.submissions {
            let same_repo = s
                .repo
                .as_deref()
                .zip(repo)
                .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
            if !same_repo && s.root != root {
                continue;
            }
            ensure!(
                s.finished.is_some_and(|t| t < created),
                "Another release operation started. Inspect the result and review again."
            );
            ensure!(
                !same_repo || s.effect.is_none() || s.effect != *effect,
                "Already submitted recently. Check GitHub before trying again in three minutes."
            );
        }
        Ok(index)
    }
}

struct Admission<'a> {
    service: &'a Service,
    token: &'a str,
}

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        // Includes timeouts and disconnects: neither proves the mutation failed.
        let mut state = self.service.state.lock().unwrap();
        let submission = state
            .submissions
            .iter_mut()
            .find(|s| s.token == self.token)
            .unwrap();
        submission.finished = Some(Instant::now());
    }
}

impl Service {
    // Reserve before any asynchronous reads. A slower, older preview must not
    // replace a newer one, even when the new request fails validation.
    fn reserve(&self, owner: String) -> String {
        let token = Uuid::new_v4().to_string();
        let mut state = self.state.lock().unwrap();
        state
            .reviews
            .retain(|r| r.owner != owner && r.created.elapsed() < PREVIEW_TTL);
        if state.reviews.len() >= 32 {
            state.reviews.pop_front();
        }
        state.reviews.push_back(Review {
            token: token.clone(),
            owner,
            created: Instant::now(),
            preview: None,
        });
        token
    }

    fn invalidate(&self, owner: &str, token: Option<&str>) {
        self.state
            .lock()
            .unwrap()
            .reviews
            .retain(|r| r.owner != owner || token.is_some_and(|token| token != r.token));
    }

    fn issue(&self, token: &str, request: &Value, plan: Value) -> Result<Value> {
        let mut state = self.state.lock().unwrap();
        let index = state.check(token, &plan)?;
        let response = json!({"token":token,"plan":plan});
        state.reviews[index].preview = Some(Preview {
            request: request.clone(),
            plan,
        });
        Ok(response)
    }

    fn consume(&self, owner: &str, token: &str) -> Result<Preview> {
        let mut state = self.state.lock().unwrap();
        let review = state
            .reviews
            .iter_mut()
            .find(|r| r.token == token && r.owner == owner)
            .context("Open a new release preview on this connection")?;
        let preview = review
            .preview
            .take()
            .context("Release preview already used")?;
        ensure!(
            review.created.elapsed() < PREVIEW_TTL,
            "Release preview expired; preview again"
        );
        Ok(preview)
    }

    fn admit<'a>(&'a self, token: &'a str, plan: &Value) -> Result<Admission<'a>> {
        let mut state = self.state.lock().unwrap();
        let index = state.check(token, plan)?;
        ensure!(
            state.submissions.len() < 64,
            "Too many recent release operations; wait and refresh"
        );
        let review = state.reviews.remove(index).unwrap();
        state.submissions.push(Submission {
            token: review.token,
            root: required(plan, "root")?.into(),
            repo: plan["repo"].as_str().map(str::to_owned),
            effect: post_identity(plan),
            finished: None,
        });
        Ok(Admission {
            service: self,
            token,
        })
    }
}

struct Checkout {
    root: PathBuf,
    env: BTreeMap<String, String>,
    cancel: CancellationToken,
    branch: String,
    sha: String,
    repo: Option<String>,
}

fn required<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
    input[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("Missing {key}"))
}

fn number(input: &Value, key: &str) -> Result<u64> {
    input[key]
        .as_u64()
        .filter(|n| *n > 0)
        .with_context(|| format!("Invalid {key}"))
}

// Do not echo remote URLs (which can contain credentials) or let an origin choose a gh host.
fn github_slug(url: &str) -> Option<&str> {
    let path = [
        "https://github.com/",
        "git@github.com:",
        "ssh://git@github.com/",
    ]
    .iter()
    .find_map(|prefix| url.strip_prefix(prefix))?
    .trim_end_matches('/');
    let slug = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = slug.split_once('/')?;
    [owner, repo]
        .iter()
        .all(|s| {
            !s.is_empty()
                && s.len() <= 100
                && !s.starts_with(['-', '.'])
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
        .then_some(slug)
}

fn version(input: &Value, native: bool) -> Result<Version> {
    let raw = required(input, "version")?;
    ensure!(raw.len() <= 64, "Version is too long");
    let v =
        Version::parse(raw.strip_prefix('v').unwrap_or(raw)).context("Use a semantic version")?;
    ensure!(
        v.build.is_empty(),
        "Build metadata cannot identify a release"
    );
    if native && !v.pre.is_empty() {
        ensure!(
            v.pre
                .as_str()
                .strip_prefix("beta.")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
            "Native prereleases must use beta.N"
        );
    }
    Ok(v)
}

fn safe_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or("");
    path.len() <= 320
        && !path.chars().any(char::is_control)
        && command::safe_path(path).is_ok()
        && !path
            .split(['/', '\\'])
            .any(|part| matches!(part, "" | "." | ".git"))
        && !matches!(
            name,
            ".npmrc" | ".netrc" | ".pypirc" | ".git-credentials" | "auth.json"
        )
        && !name.starts_with(".env")
        && !name.starts_with("id_rsa")
        && !name.starts_with("id_ed25519")
        && ![
            ".key",
            ".p12",
            ".pem",
            ".jks",
            ".keystore",
            "key.properties",
            "credentials.json",
            "google-services.json",
        ]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

fn changed_files(status: &str) -> Vec<&str> {
    let mut files = Vec::new();
    let mut entries = status.split_terminator('\0');
    while let Some(row) = entries.next() {
        let Some(path) = row.get(3..) else { continue };
        let state = &row[..2];
        if state.contains(['R', 'C']) {
            entries.next();
        } else if matches!(state, " M" | "M " | "MM" | "A " | "AM" | "??") && safe_file(path) {
            files.push(path);
        }
    }
    files
}

impl Checkout {
    async fn open(manager: &AgentManager, context: &RequestContext, agent: &Value) -> Result<Self> {
        let env = manager.app()?.config.environment();
        let cancel = context.cancellation();
        let root = command::require_worktree_root(
            Path::new(required(agent, "cwd")?),
            &env,
            cancel.clone(),
        )
        .await?;
        let mut checkout = Self {
            root,
            env,
            cancel,
            branch: String::new(),
            sha: String::new(),
            repo: None,
        };
        let (sha, branch, url) = tokio::try_join!(
            checkout.git(&["rev-parse", "--verify", "HEAD"]),
            checkout.git(&["branch", "--show-current"]),
            checkout.optional(&["remote", "get-url", "origin"])
        )?;
        checkout.sha = sha.trim().to_owned();
        checkout.branch = branch.trim().to_owned();
        checkout.repo = url.as_deref().and_then(github_slug).map(str::to_owned);
        Ok(checkout)
    }

    fn slug(&self) -> Result<&str> {
        self.repo.as_deref().context(
            "Set origin to a GitHub.com SSH or HTTPS repository without inline credentials",
        )
    }

    fn canonical(&self) -> bool {
        self.repo
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(NATIVE_REPO))
    }

    async fn git(&self, args: &[&str]) -> Result<String> {
        let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let bytes = command::checked(
            &self.root,
            &args,
            &self.env,
            self.cancel.clone(),
            4 << 20,
            command::READ_TIMEOUT,
        )
        .await
        .map_err(|_| anyhow::anyhow!("Git {} failed; check the checkout and refresh", args[0]))?;
        String::from_utf8(bytes).context("Release management requires UTF-8 Git metadata")
    }

    async fn optional(&self, args: &[&str]) -> Result<Option<String>> {
        command::optional(&self.root, args, &self.env, self.cancel.clone())
            .await
            .map_err(|_| anyhow::anyhow!("Could not inspect the Git checkout"))
    }

    async fn status(&self) -> Result<String> {
        self.git(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--renames",
        ])
        .await
    }

    async fn collection(&self) -> Result<Option<Version>> {
        let Some(raw) = self
            .optional(&["show", &format!("{}:packaging/release.json", self.sha)])
            .await?
        else {
            return Ok(None);
        };
        Ok(serde_json::from_str(&raw)
            .ok()
            .and_then(|v| version(&v, self.canonical()).ok()))
    }

    async fn inspect(&self) -> Result<Value> {
        let describe = [
            "describe",
            "--tags",
            "--match",
            "v[0-9]*",
            "--abbrev=0",
            &self.sha,
        ];
        let tree = format!("{}:.github/workflows", self.sha);
        let list = ["ls-tree", "--name-only", &tree];
        let (status, collection, tag, entries) = tokio::try_join!(
            self.status(),
            self.collection(),
            self.optional(&describe),
            self.optional(&list)
        )?;
        let files = changed_files(&status);
        let workflows: Vec<_> = entries
            .as_deref()
            .unwrap_or("")
            .lines()
            .filter(|s| workflow::filename(s))
            .take(40)
            .collect();
        let native =
            self.canonical() || (collection.is_some() && workflows.contains(&workflow::NATIVE));
        let mut current = collection;
        if current.is_none()
            && let Some(package) = self
                .optional(&["show", &format!("{}:package.json", self.sha)])
                .await?
        {
            current = serde_json::from_str(&package)
                .ok()
                .and_then(|v| version(&v, false).ok());
        }
        let current = current.or_else(|| {
            tag.as_deref()
                .and_then(|s| s.strip_prefix('v')?.parse().ok())
        });
        let next = current.as_ref().and_then(|v| {
            if v.pre.is_empty() {
                Some(Version::new(v.major, v.minor, v.patch.checked_add(1)?).to_string())
            } else {
                Some(Version::new(v.major, v.minor, v.patch).to_string())
            }
        });
        Ok(
            json!({"branch":self.branch,"sha":self.sha,"repo":self.repo,"native":native,
            "version":current.map(|v| v.to_string()),"next":next,"tag":tag,"dirty":!status.is_empty(),
            "files":&files[..files.len().min(MAX_FILES)],"eligible":files.len(),"workflows":workflows}),
        )
    }

    async fn prepare(&self, input: &Value) -> Result<Value> {
        let v = version(input, self.canonical())?;
        let tag = self
            .optional(&[
                "describe",
                "--tags",
                "--match",
                "v[0-9]*",
                "--exclude",
                &format!("v{v}"),
                "--abbrev=0",
                &self.sha,
            ])
            .await?;
        let mut range = self.sha.clone();
        if let Some(base) = tag.as_deref() {
            command::request_ref(base, "version tag")?;
            range = format!("refs/tags/{base}..{}", self.sha);
        }
        let log = self
            .git(&["log", "--no-merges", "--format=%s", "-41", &range, "--"])
            .await?;
        let mut notes = format!("## {v} - {}", chrono::Utc::now().date_naive());
        for line in log
            .lines()
            .take(40)
            .filter_map(|line| github::clean(line, 160))
        {
            notes.push_str("\n- ");
            notes.push_str(&line);
        }
        Ok(
            json!({"version":v.to_string(),"base":tag,"sha":self.sha,"notes":notes,"more":log.lines().count() > 40}),
        )
    }

    async fn commit_scope(&self, input: &Value) -> Result<Value> {
        let message = required(input, "message")?;
        ensure!(
            !message.trim().is_empty()
                && message.len() <= 512
                && !message.chars().any(char::is_control),
            "Enter a one-line commit message"
        );
        let paths = input["paths"].as_array().context("Select files")?;
        ensure!(
            (1..=MAX_FILES).contains(&paths.len()),
            "Select up to 80 files"
        );
        let status = self.status().await?;
        let changed = changed_files(&status);
        let root = tokio::fs::canonicalize(&self.root).await?;
        let mut args = vec!["hash-object", "--no-filters", "--"];
        for item in paths {
            let path = item.as_str().context("Invalid selected path")?;
            ensure!(
                changed.contains(&path) && !args[3..].contains(&path),
                "Selection changed; refresh files"
            );
            let full = self.root.join(path);
            let metadata = tokio::fs::symlink_metadata(&full).await?;
            ensure!(
                metadata.is_file()
                    && metadata.len() <= 16 << 20
                    && tokio::fs::canonicalize(full).await?.starts_with(&root),
                "Select regular checkout files up to 16 MiB"
            );
            args.push(path);
        }
        let hashes = self.git(&args).await?;
        ensure!(
            hashes.lines().count() == paths.len(),
            "Could not pin the selected contents"
        );
        Ok(json!({"paths":paths,"message":message,"contents":hashes.lines().collect::<Vec<_>>()}))
    }

    async fn push_scope(&self, request: &Value, tag: bool) -> Result<Value> {
        let url = self
            .git(&["remote", "get-url", "--push", "--all", "origin"])
            .await?;
        let url = url.trim();
        ensure!(
            github_slug(url) == Some(self.slug()?),
            "Push destination must match the single GitHub origin"
        );
        let destination = if tag {
            let v = version(request, self.canonical())?;
            if self.canonical() {
                ensure!(
                    self.collection().await?.as_ref() == Some(&v),
                    "Commit the matching collection version before tagging"
                );
            }
            format!("refs/tags/v{v}")
        } else {
            command::request_ref(&self.branch, "branch")?;
            format!("refs/heads/{}", self.branch)
        };
        Ok(json!({"url":url,"ref":destination}))
    }

    async fn plan(&self, request: &Value) -> Result<Value> {
        let kind = required(request, "kind")?;
        let repository_id = if matches!(kind, "dispatch" | "retry" | "publish") {
            Some(self.repository_id().await?)
        } else {
            None
        };
        let details = match kind {
            "commit" => self.commit_scope(request).await?,
            "push" | "tag" => self.push_scope(request, kind == "tag").await?,
            "retry" => {
                let run = self.failed_run(number(request, "run")?).await?;
                ensure!(
                    request
                        .get("attempt")
                        .is_none_or(|attempt| attempt == &run["attempt"]),
                    "The failed attempt changed; refresh the run before retrying"
                );
                run
            }
            "dispatch" => self.dispatch_scope(request).await?,
            "publish" => self.publish_scope(request).await?,
            _ => bail!("Unknown release operation"),
        };
        Ok(json!({
            "kind":kind, "root":self.root, "repo":self.repo, "repositoryId":repository_id,
            "branch":self.branch, "sha":self.sha, "details":details
        }))
    }

    async fn apply(&self, manager: &AgentManager, plan: &Value) -> Result<Value> {
        let details = &plan["details"];
        let kind = required(plan, "kind")?;
        match kind {
            "commit" => {
                let app = manager.app()?;
                return app.git.operation("checkout.commit_selected.request", details, &self.root, None, self.cancel.clone()).await
                    .map_err(|_| anyhow::anyhow!("Commit did not settle successfully. Inspect HEAD, hooks, and signing before retrying."));
            }
            "push" | "tag" => {
                let reference = required(details, "ref")?;
                let spec = format!("{}:{reference}", self.sha);
                self.git(&[
                    "push",
                    "--no-follow-tags",
                    "--recurse-submodules=no",
                    "--",
                    required(details, "url")?,
                    &spec,
                ])
                .await?;
                manager.app()?.git.invalidate(&self.root).await?;
            }
            "retry" => {
                self.post(
                    &format!("actions/runs/{}/rerun-failed-jobs", number(details, "id")?),
                    None,
                )
                .await?
            }
            "dispatch" => {
                self.post(
                    &format!(
                        "actions/workflows/{}/dispatches",
                        required(details, "workflow")?
                    ),
                    Some(&details["body"]),
                )
                .await?
            }
            "publish" => self.post("releases", Some(details)).await?,
            _ => unreachable!(),
        }
        Ok(json!({"success":true,"kind":kind}))
    }
}

// A GitHub preflight can take several round trips. Recheck the live desk owner
// and target after those reads, immediately before mutation admission.
async fn reauthorize(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
) -> Result<()> {
    let id = required(agent, "id")?;
    manager.authorize(context.principal(), id).await?;
    let current = manager
        .agent_snapshot(id)
        .await?
        .context("Session no longer exists")?;
    let app = manager.app()?;
    let directory = app
        .projects
        .workspace(required(agent, "workspaceId")?)
        .await?
        .context("Session directory no longer exists")?;
    ensure!(
        current["archivedAt"].is_null()
            && current["internal"] != true
            && current["workspaceId"] == agent["workspaceId"]
            && current["cwd"] == agent["cwd"]
            && directory["archivedAt"].is_null()
            && directory["cwd"] == workspace["cwd"]
            && directory["projectId"] == workspace["projectId"]
            && super::desk::in_directory(&directory, required(agent, "cwd")?).await
            && app
                .projects
                .project(required(workspace, "projectId")?)
                .await?
                .is_some_and(|p| p["archivedAt"].is_null()),
        "Session changed; reopen release tools"
    );
    ensure!(
        context.is_live()
            && !context.is_host_channel()
            && !context.is_routed()
            && context.principal()["kind"] == "owner"
            && context.allows("workspace.read")
            && context.allows("workspace.write")
            && context.allows("daemon.manage"),
        "Release operation no longer permitted"
    );
    Ok(())
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    ensure!(
        serde_json::to_vec(input)?.len() <= 48 * 1024,
        "Release input exceeds 48 KiB"
    );
    let action = required(input, "action")?;
    let service = &manager.releases;
    let owner = || {
        json!([
            context.source_id(),
            context.session_id(),
            agent["id"],
            agent["workspaceId"],
            agent["cwd"],
            workspace["projectId"],
            workspace["cwd"]
        ])
        .to_string()
    };
    let task = async {
        match action {
            "cancel" => {
                service.invalidate(&owner(), Some(required(input, "token")?));
                return Ok(Value::Null);
            }
            "inspect" => service.invalidate(&owner(), None),
            "confirm" => {
                let token = required(input, "token")?;
                let preview = service.consume(&owner(), token)?;
                let checkout = Checkout::open(manager, context, agent).await?;
                let plan = checkout.plan(&preview.request).await?;
                ensure!(
                    plan == preview.plan
                        && ["sha", "repo", "branch"]
                            .iter()
                            .all(|&key| { input.get(key).is_none_or(|value| value == &plan[key]) }),
                    "Release inputs changed. Refresh and review again."
                );
                reauthorize(manager, context, agent, workspace).await?;
                let _admission = service.admit(token, &plan)?;
                return checkout.apply(manager, &plan).await;
            }
            _ => (),
        }
        let token = (action == "preview").then(|| service.reserve(owner()));
        let checkout = Checkout::open(manager, context, agent).await?;
        if action != "inspect" {
            ensure!(
                input["sha"] == checkout.sha
                    && input["repo"].as_str() == checkout.repo.as_deref()
                    && input
                        .get("branch")
                        .is_none_or(|branch| branch == &checkout.branch),
                "Checkout changed; refresh release information"
            );
        }
        match action {
            "inspect" => checkout.inspect().await,
            "runs" => checkout.runs().await,
            "run" => checkout.run(number(input, "run")?).await,
            "logs" => {
                checkout
                    .logs(number(input, "run")?, number(input, "job")?)
                    .await
            }
            "history" => checkout.history().await,
            "compare" => checkout.compare(input).await,
            "verify" => checkout.verify(input).await,
            "workflow" => checkout.workflow(required(input, "workflow")?).await,
            "prepare" => checkout.prepare(input).await,
            "preview" => {
                let request = &input["operation"];
                let plan = checkout.plan(request).await?;
                service.issue(token.as_deref().unwrap(), request, plan)
            }
            _ => bail!("Unknown release action"),
        }
    };
    let cancel = context.cancellation();
    let timeout = Duration::from_secs(if action == "verify" { 270 } else { 120 });
    tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("Release request cancelled; inspect state before resubmitting"),
        result = tokio::time::timeout(timeout, task) => result.context("Timed out. Refresh and check the result before resubmitting.")?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_never_turn_credentials_or_foreign_hosts_into_api_targets() {
        assert_eq!(
            github_slug("git@github.com:owner/project.git"),
            Some("owner/project")
        );
        for url in [
            "https://user:key@github.com/a/b",
            "https://github.com/a/../b",
            "https://github.com/x/y?key=abc",
            "https://github.com.attacker/a/b",
            "https://github.com/a/b\nhttps://github.com/a/c",
        ] {
            assert!(github_slug(url).is_none());
        }
    }

    #[test]
    fn no_implicit_renames_secrets_conflicts_or_deletions_in_release_commit() {
        assert_eq!(
            changed_files(
                "R  new\0old\0UU conflict\0 M .env.local\0 D deleted\0?? notes file\0MM version\0"
            ),
            ["notes file", "version"]
        );
    }

    #[test]
    fn approval_cannot_be_stolen_or_replayed() {
        let service = Service::default();
        let token = service.reserve("owner".into());
        service
            .issue(
                &token,
                &json!({"kind":"push"}),
                json!({"root":"/a","sha":"123"}),
            )
            .unwrap();
        assert!(service.consume("other", &token).is_err());
        assert_eq!(service.consume("owner", &token).unwrap().plan["sha"], "123");
        assert!(service.consume("owner", &token).is_err());
    }

    #[test]
    fn late_preview_cancellation_and_refresh_cannot_authorize_stale_plans() {
        let service = Service::default();
        let plan = json!({"root":"/a","kind":"push"});
        let old = service.reserve("owner".into());
        let new = service.reserve("owner".into());
        assert!(service.issue(&old, &Value::Null, plan.clone()).is_err());
        service.issue(&new, &Value::Null, plan.clone()).unwrap();
        service.invalidate("owner", Some(&old));
        service.consume("owner", &new).unwrap();
        service.invalidate("owner", None);
        assert!(service.admit(&new, &plan).is_err());

        let cancelled = service.reserve("owner".into());
        service.issue(&cancelled, &Value::Null, plan).unwrap();
        service.invalidate("owner", Some(&cancelled));
        assert!(service.consume("owner", &cancelled).is_err());
    }

    #[test]
    fn dispatch_cooldown_survives_a_lost_reply_but_does_not_block_other_inputs() {
        let service = Service::default();
        let plan = json!({
            "kind":"dispatch","repo":"owner/repo","root":"/a",
            "details":{"workflow":"build.yml","body":{"ref":"main","inputs":{"platform":"linux"}}}
        });
        let token = service.reserve("owner".into());
        service.issue(&token, &Value::Null, plan.clone()).unwrap();
        service.consume("owner", &token).unwrap();
        drop(service.admit(&token, &plan).unwrap());
        let next = service.reserve("other".into());
        assert!(service.issue(&next, &Value::Null, plan.clone()).is_err());
        let mut changed = plan;
        changed["details"]["body"]["inputs"]["platform"] = json!("windows");
        assert!(service.issue(&next, &Value::Null, changed).is_ok());
    }

    #[test]
    fn competing_checkouts_and_unknown_post_outcomes_cannot_repeat_a_run_attempt() {
        let service = Service::default();
        let first =
            json!({"root":"/a","repo":"Owner/Repo","kind":"retry","details":{"id":9,"attempt":1}});
        let mut second =
            json!({"root":"/b","repo":"owner/repo","kind":"retry","details":{"id":9,"attempt":1}});
        let review = |owner: &str, plan: &Value| {
            let token = service.reserve(owner.into());
            service.issue(&token, &Value::Null, plan.clone()).unwrap();
            service.consume(owner, &token).unwrap();
            token
        };
        let a = review("one", &first);
        let b = review("two", &second);
        let active = service.admit(&a, &first).unwrap();
        assert!(service.admit(&b, &second).is_err());
        drop(active);
        assert!(service.admit(&b, &second).is_err());
        let fresh = service.reserve("two".into());
        assert!(service.issue(&fresh, &Value::Null, second.clone()).is_err());
        second["details"]["attempt"] = json!(2);
        let next = review("two", &second);
        assert!(service.admit(&next, &second).is_ok());
    }
}
