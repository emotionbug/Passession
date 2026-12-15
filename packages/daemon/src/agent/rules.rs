//! Project policy is a launch snapshot, not a grant to start jobs. Native OMP
//! configuration is a separate, host-wide store and is opened only on request.
mod config;
mod patterns;

use super::{AgentManager, desk, memory, required, storage, teams};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use tokio::io::AsyncReadExt;

const MAX_POLICY: usize = 32 * 1024;

#[derive(Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Saved {
    revision: String,
    rules: ProjectRules,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ProjectRules {
    pub(super) enabled: bool,
    pub(super) instructions: String,
    pub(super) model: String,
    pub(super) effort: String,
    pub(super) max_parallel: u8,
    pub(super) final_checks: Vec<String>,
    pub(super) max_repairs: u8,
}

impl Default for ProjectRules {
    fn default() -> Self {
        Self {
            enabled: false,
            instructions: String::new(),
            model: String::new(),
            effort: String::new(),
            max_parallel: 0,
            final_checks: Vec::new(),
            max_repairs: 1,
        }
    }
}

pub(super) fn effort(value: &str) -> bool {
    psess_protocol::providers::valid_omp_effort(value) && !memory::sensitive(value)
}

fn model_id(value: &str) -> bool {
    // Check components separately: provider/model can easily exceed the
    // detection threshold for an opaque token. Date-stamped models are common.
    value.len() <= 256
        && value.contains('/')
        && !value.starts_with('-')
        && !value.split('/').next().unwrap_or_default().contains(':')
        && value.split(['/', ':']).all(|part| {
            let base = part
                .rsplit_once('-')
                .filter(|(_, suffix)| {
                    suffix.len() == 8
                        && suffix.starts_with("20")
                        && suffix.bytes().all(|c| c.is_ascii_digit())
                })
                .map_or(part, |(base, _)| base);
            base.as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-.+".contains(&c))
                && !memory::sensitive(base)
        })
}

impl ProjectRules {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.enabled || self == &Self::default(),
            "Clear project defaults before disabling rules"
        );
        ensure!(
            self.max_parallel <= 32 && self.max_repairs <= 3,
            "Use 0–32 concurrent workers and 0–3 repairs"
        );
        ensure!(
            self.instructions.len() <= 4096 && !memory::sensitive(&self.instructions),
            "Instructions must fit in 4096 bytes and contain no credentials or private links"
        );
        ensure!(
            self.effort.is_empty() || effort(&self.effort),
            "Invalid OMP reasoning level"
        );
        ensure!(
            self.model.is_empty()
                || model_id(&self.model)
                || self
                    .model
                    .strip_prefix('@')
                    .is_some_and(|role| config::CHAT_ROLES.contains(&role)),
            "Use provider/model or a built-in @role"
        );
        validate_checks(&self.final_checks)
    }
}

pub(super) fn validate_checks(commands: &[String]) -> Result<()> {
    super::checks::validate_commands(commands)?;
    ensure!(commands.len() <= 12, "Use at most 12 verification commands");
    for (i, check) in commands.iter().enumerate() {
        ensure!(
            check.len() <= 512
                && check.trim() == check
                && !check.chars().any(char::is_control)
                && !commands[..i].contains(check)
                && !memory::sensitive(check),
            "Use unique, single-line checks up to 512 bytes without private data"
        );
        ensure!(
            !check
                .split(|c: char| !c.is_alphanumeric() && c != '-')
                .any(|word| {
                    ["commit", "push", "publish", "release"]
                        .iter()
                        .any(|w| word.eq_ignore_ascii_case(w))
                }),
            "Committing, pushing and publishing require separate approval"
        );
    }
    Ok(())
}

fn path(home: &Path, project: &str) -> PathBuf {
    home.join("agent-rules")
        .join(format!("{}.json", teams::project_key(project)))
}

async fn read(path: &Path) -> Result<Saved> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Saved::default()),
        Err(err) => return Err(err.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_POLICY as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(bytes.len() <= MAX_POLICY, "Project rules exceed 32 KiB");
    let saved = serde_json::from_slice::<Saved>(&bytes)
        .map_err(|_| anyhow::anyhow!("Invalid saved project rules"))?;
    saved.rules.validate()?;
    Ok(saved)
}

pub(super) async fn load(home: &Path, project: &str) -> Result<ProjectRules> {
    Ok(read(&path(home, project)).await?.rules)
}

/// Absence means this runtime cannot report its settings. An empty report is
/// authoritative: a preset or a session edit can explicitly unset every role.
pub(crate) fn reviewed_omp_roles(roles: &Value) -> Value {
    let Some(selectors) = config::reviewed(roles) else {
        return Value::Null;
    };
    Value::Object(
        selectors
            .map(|(key, id)| (key.to_owned(), json!(id)))
            .collect(),
    )
}

/// Only reviewed selectors, never provider settings, environment or credentials.
pub(super) async fn model_roles(
    manager: &AgentManager,
    agent: &Value,
    workspace: &Value,
) -> Result<BTreeMap<String, String>> {
    if let Some(selectors) = config::reviewed(&agent["runtimeInfo"]["_ompRoles"]) {
        return Ok(selectors
            .map(|(key, id)| (key.to_owned(), id.to_owned()))
            .collect());
    }
    config::session_roles(manager, agent, workspace).await
}

fn token(owner: &str, revision: &str, next: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(owner);
    hash.update([0]);
    hash.update(revision);
    hash.update([0]);
    hash.update(next);
    hex::encode(hash.finalize())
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
    let provider = required(agent, "provider")?;
    let entry = app.providers.entry(provider)?;
    let action = required(input, "action")?;
    let owner = || {
        json!([
            context.source_id(),
            context.session_id(),
            agent["id"],
            agent["workspaceId"],
            agent["cwd"],
            project,
            provider
        ])
        .to_string()
    };
    if action != "get" {
        ensure!(
            input["projectId"] == project && input["provider"] == provider,
            "Session or directory changed"
        );
    }
    let mut data = match action {
        "get" => {
            let saved = read(&path(&app.home, project)).await?;
            json!({"revision":saved.revision,"rules":saved.rules,"omp":entry.spec.family == "omp", "supported":entry.enabled && teams::native_supported(&entry.spec)})
        }
        "suggest" => patterns::suggest(manager, context, agent, workspace).await?,
        "preview" | "apply" => {
            let _gate = manager.team_locks.lock(project).await;
            let path = path(&app.home, project);
            let saved = read(&path).await?;
            ensure!(
                input["revision"] == saved.revision,
                "Project rules changed; reload before saving"
            );
            let rules = ProjectRules::deserialize(&input["rules"])
                .map_err(|_| anyhow::anyhow!("Invalid project rules"))?;
            rules.validate()?;
            ensure!(rules != saved.rules, "No project rule changes");
            if rules.enabled {
                ensure!(
                    entry.enabled && teams::native_supported(&entry.spec),
                    "Use an OMP session with extension support to enable rules"
                );
                app.projects
                    .assert_automation_allowed(required(agent, "workspaceId")?)
                    .await?;
            }
            let proof = token(&owner(), &saved.revision, &serde_json::to_vec(&rules)?);
            if action == "preview" {
                json!({"token":proof,"rules":rules})
            } else {
                ensure!(
                    input["confirmed"] == true && input["token"] == proof,
                    "Review and confirm the current project rules first"
                );
                let next = Saved {
                    revision: uuid::Uuid::new_v4().to_string(),
                    rules,
                };
                let bytes = serde_json::to_vec(&next)?;
                ensure!(bytes.len() <= MAX_POLICY, "Project rules exceed 32 KiB");
                desk::reauthorize(manager, context, agent, workspace).await?;
                ensure!(
                    std::sync::Arc::ptr_eq(&entry, &app.providers.entry(provider)?),
                    "Provider changed. Preview project rules again."
                );
                storage::atomic_bytes(&path, &bytes).await?;
                json!({"revision":next.revision,"rules":next.rules})
            }
        }
        "config" | "previewConfig" | "applyConfig" | "previewRestore" | "restore" => {
            let files = config::files(manager, agent)?
                .context("Open an OMP session to edit native settings")?;
            let _lock = config::LOCK.lock().await;
            if matches!(action, "applyConfig" | "restore") {
                desk::reauthorize(manager, context, agent, workspace).await?;
                ensure!(
                    std::sync::Arc::ptr_eq(&entry, &app.providers.entry(provider)?),
                    "Provider changed. Preview OMP settings again."
                );
            }
            let owner = owner();
            let context = context.clone();
            let input = config::Request::parse(input)?;
            tokio::task::spawn_blocking(move || files.operate(input, &owner, || context.is_live()))
                .await??
        }
        _ => bail!("Unknown project rules action"),
    };
    ensure!(context.is_live(), "Rules request canceled");
    data["projectId"] = json!(project);
    data["provider"] = json!(provider);
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn runtime_roles_are_authoritative_even_when_empty_and_never_project_private_fields() {
        assert_eq!(reviewed_omp_roles(&Value::Null), Value::Null);
        assert_eq!(reviewed_omp_roles(&json!({})), json!({}));
        assert_eq!(
            reviewed_omp_roles(&json!({
                "default":null, "smol":"router/vendor/chat:free:adaptive-v2, p/b",
                "task":"p/not-a-secret", "plan":"p/chat:token", "vision":"p/a\n",
                "env":{"FOO":"private"}, "custom":"p/custom", "commit":["p/other"]
            })),
            json!({"smol":"router/vendor/chat:free:adaptive-v2, p/b"})
        );
    }

    #[test]
    fn project_reasoning_allows_provider_ids_but_not_commands_or_credentials() -> Result<()> {
        let mut rules = ProjectRules {
            enabled: true,
            effort: "adaptive-v2".into(),
            model: "router/vendor/chat:free".into(),
            ..Default::default()
        };
        rules.validate()?;
        for invalid in [
            "--preset",
            "a b",
            "a/b",
            "a:b",
            "secret-value",
            "sk-abcdefghij",
        ] {
            rules.effort = invalid.into();
            assert!(rules.validate().is_err(), "{invalid}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn inactive_projects_do_not_inherit_sibling_defaults() -> Result<()> {
        let home = tempfile::tempdir()?;
        let mut saved = Saved::default();
        saved.rules.enabled = true;
        saved.rules.instructions = "Keep the CLI stable".into();
        saved.rules.max_repairs = 0;
        saved.rules.max_parallel = 3;
        storage::atomic_bytes(
            &path(home.path(), "../project"),
            &serde_json::to_vec(&saved)?,
        )
        .await?;
        assert!(load(home.path(), "project").await? == ProjectRules::default());
        assert!(load(home.path(), "../project").await? == saved.rules);
        saved.rules.max_repairs = 4;
        assert!(saved.rules.validate().is_err());
        saved.rules.max_repairs = 1;
        saved.rules.final_checks = vec!["git push".into()];
        assert!(saved.rules.validate().is_err());
        Ok(())
    }
}
