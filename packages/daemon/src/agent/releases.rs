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
    previews: Mutex<VecDeque<Preview>>,
}

struct Preview {
    token: String,
    owner: String,
    created: Instant,
    request: Value,
    plan: Value,
}

impl Service {
    fn issue(&self, owner: String, request: Value, plan: Value) -> Value {
        let token = Uuid::new_v4().to_string();
        let response = json!({"token":token,"plan":plan});
        let mut previews = self.previews.lock().unwrap();
        previews.retain(|p| p.created.elapsed() < PREVIEW_TTL);
        if previews.len() >= 32 {
            previews.pop_front();
        }
        previews.push_back(Preview {
            token,
            owner,
            created: Instant::now(),
            request,
            plan,
        });
        response
    }

    fn consume(&self, owner: &str, token: &str) -> Result<Preview> {
        let mut previews = self.previews.lock().unwrap();
        let index = previews
            .iter()
            .position(|p| p.token == token && p.owner == owner)
            .context("Open a new release preview on this connection")?;
        let preview = previews.remove(index).unwrap();
        ensure!(
            preview.created.elapsed() < PREVIEW_TTL,
            "Release preview expired; preview again"
        );
        Ok(preview)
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
        let details = match kind {
            "commit" => self.commit_scope(request).await?,
            "push" | "tag" => self.push_scope(request, kind == "tag").await?,
            "retry" => self.failed_run(number(request, "run")?).await?,
            "dispatch" => self.dispatch_scope(request).await?,
            "publish" => self.publish_scope(request).await?,
            _ => bail!("Unknown release operation"),
        };
        Ok(
            json!({"kind":kind,"root":self.root,"repo":self.repo,"branch":self.branch,"sha":self.sha,"details":details}),
        )
    }

    async fn apply(&self, manager: &AgentManager, preview: Preview) -> Result<Value> {
        let plan = self.plan(&preview.request).await?;
        ensure!(
            plan == preview.plan,
            "Release inputs changed. Refresh and review again."
        );
        let details = &plan["details"];
        let kind = required(&plan, "kind")?;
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

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    _workspace: &Value,
    input: &Value,
) -> Result<Value> {
    ensure!(
        serde_json::to_vec(input)?.len() <= 48 * 1024,
        "Release input exceeds 48 KiB"
    );
    let owner = json!([
        context.source_id(),
        context.session_id(),
        agent["id"],
        agent["workspaceId"],
        agent["cwd"]
    ])
    .to_string();
    let action = required(input, "action")?;
    let task = async {
        let checkout = Checkout::open(manager, context, agent).await?;
        if !matches!(action, "inspect" | "confirm") {
            ensure!(
                input["sha"] == checkout.sha && input["repo"].as_str() == checkout.repo.as_deref(),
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
                Ok(manager.releases.issue(owner, request.clone(), plan))
            }
            "confirm" => {
                let preview = manager
                    .releases
                    .consume(&owner, required(input, "token")?)?;
                checkout.apply(manager, preview).await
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
        let reply = service.issue("owner".into(), json!({"kind":"push"}), json!({"sha":"123"}));
        let token = reply["token"].as_str().unwrap();
        assert!(service.consume("other", token).is_err());
        assert_eq!(service.consume("owner", token).unwrap().plan["sha"], "123");
        assert!(service.consume("owner", token).is_err());
    }
}
