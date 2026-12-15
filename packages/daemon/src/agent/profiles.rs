//! Project-owned execution policy. Only names, never MCP configuration or credentials,
//! are portable. Each new OMP runtime takes one snapshot for both argv and host tools.
use super::{AgentManager, required, rules, storage, teams};
use crate::{
    providers::api::{LaunchContext, ProviderSpec},
    transport::RequestContext,
};
use anyhow::{Context, Result, bail, ensure};
use psess_protocol::agent_team::Role;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;

pub(crate) const PROFILE_CONTEXT: &str = "PSESS_INTERNAL_OMP_POLICY";
const MAX_BYTES: usize = 256 * 1024;
const MAX_PROFILES: usize = 32;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Minimal,
    Development,
    Research,
    Orchestrator,
    Review,
    Autonomous,
    #[default]
    Custom,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Tools {
    #[default]
    History,
    Essential,
    Discoverable,
    Disabled,
}

fn enabled() -> bool {
    true
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Profile {
    name: String,
    pub role: Mode,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp: Option<Vec<String>>,
    #[serde(default)]
    pub tools: Tools,
    #[serde(default = "enabled")]
    pub skills: bool,
    #[serde(default)]
    pub skill_names: Vec<String>,
    #[serde(default)]
    pub context: u32,
    #[serde(default)]
    pub budget: u32,
    #[serde(default)]
    pub requests: u32,
    #[serde(default)]
    pub concurrency: u8,
    #[serde(default)]
    pub files: Vec<String>,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name == name.trim()
        && !name.chars().any(char::is_control)
}

fn named_list(names: &[String]) -> bool {
    names.len() <= 32
        && names.iter().enumerate().all(|(i, name)| {
            !name.is_empty()
                && name.len() <= 128
                && !name.starts_with('-')
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || "_-./@".contains(c))
                && !names[..i].contains(name)
        })
}

pub(super) fn validate_files(files: &[String]) -> Result<()> {
    ensure!(files.len() <= 32, "Select at most 32 files");
    for (i, file) in files.iter().enumerate() {
        // No URLs, archive/row/range selectors, Windows aliases, shell expansions or globs.
        ensure!(
            file.len() <= 256
                && file.split('/').all(|part| {
                    !part.is_empty()
                        && !part.ends_with('.')
                        && part == part.trim()
                        && !part.eq_ignore_ascii_case(".git")
                        && part
                            .chars()
                            .all(|c| c.is_alphanumeric() || "_-. +()".contains(c))
                        && !reserved_device(part)
                })
                && !files[..i]
                    .iter()
                    .any(|s| super::missions::overlap(("", s), ("", file))),
            "Use unique workspace-relative file names without selectors, glob or parent components"
        );
    }
    Ok(())
}

fn reserved_device(part: &str) -> bool {
    let name = part
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    matches!(name.trim_end(), "AUX" | "NUL" | "CON" | "PRN")
        || matches!(
            name.trim_end().as_bytes(),
            [b'C', b'O', b'M', b'0'..=b'9'] | [b'L', b'P', b'T', b'0'..=b'9']
        )
}

impl Profile {
    fn validate(&self) -> Result<()> {
        ensure!(valid_name(&self.name), "Profile name must be 1–64 bytes");
        let model = &self.model;
        ensure!(
            model.is_empty()
                || (model.len() <= 256
                    && !model.starts_with('-')
                    && model
                        .chars()
                        .all(|c| c.is_alphanumeric() || "_-.+/@:".contains(c))
                    && (model.strip_prefix('@').is_some_and(|id| !id.is_empty())
                        || model
                            .split_once('/')
                            .is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty()))),
            "Use provider/model or @role for the OMP model"
        );
        ensure!(
            self.effort.is_empty() || rules::effort(&self.effort),
            "Invalid OMP effort"
        );
        ensure!(
            self.instructions.len() <= 4096 && !self.instructions.contains('\0'),
            "Instructions exceed 4096 bytes or contain NUL"
        );
        ensure!(
            self.mcp.as_deref().is_none_or(named_list) && named_list(&self.skill_names),
            "Use at most 32 distinct MCP or skill names, each up to 128 bytes"
        );
        ensure!(
            self.context == 0 || (4096..=2_000_000).contains(&self.context),
            "Context threshold must be 4096–2000000 tokens or zero"
        );
        ensure!(
            self.budget <= 10_000 && self.requests <= 10_000 && self.concurrency <= 32,
            "Maximums: $10000, 10000 worker requests and 32 concurrent workers"
        );
        validate_files(&self.files)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    revision: String,
    active: Option<String>,
    profiles: Vec<Profile>,
}

impl Default for Saved {
    fn default() -> Self {
        let profiles = [
            ("Minimal", Mode::Minimal, Tools::Disabled, 1),
            ("Development", Mode::Development, Tools::History, 0),
            ("Research", Mode::Research, Tools::Discoverable, 2),
            ("Orchestrator", Mode::Orchestrator, Tools::Disabled, 4),
            ("Review", Mode::Review, Tools::Disabled, 1),
            ("Autonomous", Mode::Autonomous, Tools::History, 2),
        ]
        .into_iter()
        .map(|(name, role, tools, concurrency)| Profile {
            name: name.to_owned(),
            role,
            tools,
            concurrency,
            model: String::new(),
            effort: String::new(),
            instructions: String::new(),
            skills: role != Mode::Minimal,
            skill_names: Vec::new(),
            mcp: (tools == Tools::Disabled).then(Vec::new),
            files: Vec::new(),
            context: 0,
            budget: 0,
            requests: if role == Mode::Autonomous { 100 } else { 0 },
        })
        .collect();
        Self {
            profiles,
            active: None,
            revision: String::new(),
        }
    }
}

fn directory(home: &Path, project: &str) -> PathBuf {
    home.join("agent-profiles")
        .join(teams::project_key(project))
}

async fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(bytes.len() <= MAX_BYTES, "OMP policy exceeds 256 KiB");
    serde_json::from_slice(&bytes)
        .map(Some)
        .context("Saved OMP policy is unreadable")
}

impl Saved {
    async fn load(path: &Path) -> Result<Option<Self>> {
        let Some(saved) = read::<Self>(path).await? else {
            return Ok(None);
        };
        ensure!(saved.profiles.len() <= MAX_PROFILES, "Too many profiles");
        for (i, profile) in saved.profiles.iter().enumerate() {
            profile.validate()?;
            ensure!(
                !saved.profiles[..i].iter().any(|p| p.name == profile.name),
                "Duplicate profile name"
            );
        }
        ensure!(
            saved
                .active
                .as_ref()
                .is_none_or(|name| saved.profiles.iter().any(|p| p.name == *name)),
            "Active OMP profile is missing"
        );
        Ok(Some(saved))
    }

    fn change(&mut self, input: &Value) -> Result<()> {
        ensure!(
            required(input, "revision")? == self.revision,
            "Profiles changed on the host. Reload before saving."
        );
        match required(input, "action")? {
            "save" => {
                let profile = parse(input)?;
                if let Some(target) = self.profiles.iter_mut().find(|p| p.name == profile.name) {
                    ensure!(
                        input["createOnly"] == false,
                        "Profile name already exists. Choose another name."
                    );
                    ensure!(
                        self.active.as_ref() != Some(&profile.name)
                            || input["replaceActive"] == true,
                        "Confirm the change to the active profile first"
                    );
                    *target = profile;
                } else {
                    ensure!(
                        self.profiles.len() < MAX_PROFILES,
                        "Save at most 32 profiles per project"
                    );
                    self.profiles.push(profile);
                }
            }
            "activate" | "delete" => {
                let name = required(input, "name")?;
                let index = self
                    .profiles
                    .iter()
                    .position(|p| p.name == name)
                    .context("Unknown profile")?;
                if input["action"] == "activate" {
                    self.active = Some(name.to_owned());
                } else {
                    ensure!(
                        self.active.as_deref() != Some(name),
                        "Disable this profile before deleting it"
                    );
                    self.profiles.remove(index);
                }
            }
            "disable" => self.active = None,
            _ => bail!("Unknown profile action"),
        }
        self.revision = uuid::Uuid::new_v4().to_string();
        Ok(())
    }
}

fn parse(input: &Value) -> Result<Profile> {
    let profile: Profile = serde_json::from_value(input["profile"].clone())
        .context("Invalid OMP profile. Only profile fields and names, not settings or credentials, are accepted.")?;
    profile.validate()?;
    Ok(profile)
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let action = required(input, "action")?;
    if action == "preview" {
        return Ok(json!({"profile":parse(input)?}));
    }
    let project = required(workspace, "projectId")?;
    let app = manager.app()?;
    let provider = required(agent, "provider")?;
    let entry = app.providers.entry(provider)?;
    let supported = entry.enabled && teams::native_supported(&entry.spec);
    ensure!(
        input.get("projectId").is_none_or(|id| id == project)
            && input.get("provider").is_none_or(|id| id == provider),
        "Session project or provider changed. Reopen the profile editor."
    );
    let path = directory(&app.home, project).join("profiles.json");
    let _gate = if action == "list" {
        None
    } else {
        ensure!(
            context.allows("workspace.write"),
            "Profile changes are not permitted"
        );
        Some(manager.team_locks.lock(project).await)
    };
    let mut saved = Saved::load(&path).await?.unwrap_or_default();
    if action != "list" {
        let activating = action == "activate" || input["replaceActive"] == true;
        if activating {
            ensure!(
                supported,
                "Activate or replace an active profile from an OMP session with extension support"
            );
            app.projects
                .assert_automation_allowed(required(agent, "workspaceId")?)
                .await?;
        }
        saved.change(input)?;
        if activating
            && let Some(profile) = saved
                .profiles
                .iter()
                .find(|p| saved.active.as_ref() == Some(&p.name))
            && !profile.model.is_empty()
            && !profile.model.starts_with('@')
        {
            let catalog = app
                .providers
                .catalog(provider, Some(Path::new(required(agent, "cwd")?)), true)
                .await?;
            let model = teams::select_model(&catalog, &profile.model, None)?;
            teams::validate_effort(
                model,
                (!profile.effort.is_empty()).then_some(&profile.effort),
            )?;
        }
        let bytes = serde_json::to_vec(&saved)?;
        ensure!(bytes.len() <= MAX_BYTES, "Project profiles exceed 256 KiB");
        super::desk::reauthorize(manager, context, agent, workspace).await?;
        ensure!(
            std::sync::Arc::ptr_eq(&entry, &app.providers.entry(provider)?),
            "Session project or provider changed. Reopen the profile editor."
        );
        storage::atomic_bytes(&path, &bytes).await?;
    }
    let mut data = serde_json::to_value(saved)?;
    data["projectId"] = json!(project);
    data["provider"] = agent["provider"].clone();
    data["supported"] = json!(supported);
    data["omp"] = json!(entry.spec.family == "omp");
    Ok(data)
}

// Managed assignments are immutable launch facts, not user-editable labels. Never accept a
// role from a session's env or config as authority to lift the orchestrator's restrictions.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Worker {
    pub role: Role,
    pub files: Vec<String>,
}

impl Worker {
    fn path(home: &Path, project: &str, id: &str) -> PathBuf {
        directory(home, project)
            .join("workers")
            .join(format!("{}.json", teams::project_key(id)))
    }

    pub(super) async fn load(home: &Path, project: &str, id: &str) -> Result<Option<Self>> {
        let worker = read::<Self>(&Self::path(home, project, id)).await?;
        if let Some(worker) = &worker {
            validate_files(&worker.files)?;
        }
        Ok(worker)
    }

    pub(super) async fn save(&self, home: &Path, project: &str, id: &str) -> Result<()> {
        validate_files(&self.files)?;
        storage::atomic_json(&Self::path(home, project, id), &serde_json::to_value(self)?).await
    }

    // A failed launch may still have registered a session. Keep its immutable
    // scope for resume, but don't grant a future reuse of an unregistered ID
    // the worker's exemption from the lead's restrictions.
    pub(super) async fn discard_failed(
        manager: &AgentManager,
        project: &str,
        id: &str,
    ) -> Result<()> {
        if manager.agent_snapshot(id).await?.is_none() {
            tokio::fs::remove_file(Self::path(&manager.app()?.home, project, id)).await?;
        }
        Ok(())
    }
}

pub(super) async fn active(home: &Path, project: &str) -> Result<Option<Profile>> {
    let Some(saved) = Saved::load(&directory(home, project).join("profiles.json")).await? else {
        return Ok(None);
    };
    Ok(saved
        .active
        .and_then(|name| saved.profiles.into_iter().find(|p| p.name == name)))
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Policy {
    pub profile: Profile,
    pub worker: Option<Role>,
    #[serde(default)]
    rules_only: bool,
    project: Option<rules::ProjectRules>,
}

impl Policy {
    pub(crate) fn get(context: &LaunchContext) -> Result<Option<Self>> {
        if !context.env.contains_key(teams::PROJECT_CONTEXT) {
            return Ok(None);
        }
        context
            .env
            .get(PROFILE_CONTEXT)
            .map(|value| serde_json::from_str(value))
            .transpose()
            .context("Invalid bound OMP policy")
    }

    // The session metadata and the actual command must agree on the model.
    // Never reinterpret a persisted session using today's project defaults.
    pub(crate) fn for_launch(
        context: &LaunchContext,
        spec: &ProviderSpec,
        fresh: bool,
    ) -> Result<Option<Self>> {
        let Some(mut policy) = Self::get(context)? else {
            return Ok(None);
        };
        if !fresh {
            policy.project = None;
            return Ok((!policy.rules_only).then_some(policy));
        }
        if let Some(rules) = &policy.project {
            let supplied = |flag: &str| {
                spec.command
                    .iter()
                    .skip(1)
                    .any(|arg| arg.split('=').next() == Some(flag))
            };
            let p = &mut policy.profile;
            if policy.worker.is_none() {
                if p.model.is_empty() && !supplied("--model") && !supplied("-m") {
                    p.model.clone_from(&rules.model);
                }
                if p.effort.is_empty() && !supplied("--thinking") {
                    p.effort.clone_from(&rules.effort);
                }
            }
            if rules.max_parallel > 0 && (p.concurrency == 0 || rules.max_parallel < p.concurrency)
            {
                p.concurrency = rules.max_parallel;
            }
            if !p.instructions.is_empty() {
                p.instructions.push_str("\n\n");
            }
            p.instructions.push_str(
                "Passession project rules (subject to assigned role and file restrictions):\n",
            );
            p.instructions.push_str(&rules.instructions);
            p.instructions.push_str("\nVerify only after all code work, including delegated edits, is complete. Verification commands and repairs require separate approval in Passession. Never commit, push or publish a release on the strength of these rules. Obtain separate user approval for each in Passession.");
        }
        Ok(Some(policy))
    }

    pub(crate) fn project_approvals(&self) -> bool {
        self.project.is_some()
    }

    pub(crate) fn orchestrator(&self) -> bool {
        self.profile.role == Mode::Orchestrator && matches!(self.worker, None | Some(Role::Lead))
    }

    pub(crate) fn read_only(&self) -> bool {
        self.profile.role == Mode::Review
            || matches!(self.worker, Some(Role::Explore | Role::Review))
            // Only Implement receives the profile's whole-file writer. In
            // particular a verification worker must not turn into an editor.
            || (!self.profile.files.is_empty()
                && matches!(self.worker, Some(Role::Lead | Role::Verify))
                && !self.orchestrator())
    }

    pub(crate) fn restricted(&self) -> bool {
        self.read_only() || self.orchestrator() || !self.profile.files.is_empty()
    }
}

pub(super) async fn bind(context: &mut LaunchContext, project: &str) -> Result<()> {
    context.env.remove(PROFILE_CONTEXT);
    let (profile, worker, mut rules) = tokio::try_join!(
        active(&context.home, project),
        Worker::load(&context.home, project, &context.agent_id),
        rules::load(&context.home, project)
    )?;
    let rules_only = profile.is_none() && worker.is_none();
    if rules_only && !rules.enabled {
        return Ok(());
    }
    let mut profile = match profile {
        Some(profile) => profile,
        None => serde_json::from_value(json!({"name":"Team", "role":"custom"}))?,
    };
    let role = if let Some(worker) = worker {
        // A linked assignment owns both selectors, even when the role
        // requested provider-default effort. Keep the project restrictions.
        profile.model.clear();
        profile.effort.clear();
        if !worker.files.is_empty() {
            ensure!(
                profile.files.is_empty()
                    || worker.files.iter().all(|file| profile.files.contains(file)),
                "Worker files fall outside the active profile. Review the file assignments."
            );
            profile.files = worker.files;
        }
        Some(worker.role)
    } else {
        None
    };
    // The verifier reads the reviewed commands separately. They do not
    // belong in a provider's launch context or system prompt.
    rules.final_checks.clear();
    let policy = Policy {
        profile,
        worker: role,
        rules_only,
        project: rules.enabled.then_some(rules),
    };
    context
        .env
        .insert(PROFILE_CONTEXT.into(), serde_json::to_string(&policy)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_cannot_overwrite_active_policy_or_supply_mcp_commands() {
        let mut saved = Saved::default();
        saved
            .change(&json!({"action":"activate","name":"Review","revision":""}))
            .unwrap();
        let mut input = json!({"action":"save","revision":saved.revision,"createOnly":true,"profile":{"name":"Review","role":"development"}});
        assert!(saved.change(&input).is_err());
        input["createOnly"] = json!(false);
        assert!(saved.change(&input).is_err());
        input["profile"]["name"] = json!("Extra");
        input["profile"]["mcp"] = json!([{"command":"example"}]);
        assert!(saved.change(&input).is_err());
        input["profile"]["mcp"] = json!(["docs"]);
        saved.change(&input).unwrap();
        assert_eq!(saved.active.as_deref(), Some("Review"));
        assert!(saved.change(&input).is_err());
    }

    #[test]
    fn profile_effort_is_a_portable_identifier_not_a_fixed_enum() -> Result<()> {
        let mut profile: Profile = serde_json::from_value(json!({
            "name":"Review","role":"review","model":"router/vendor/chat:free","effort":"adaptive-v2"
        }))?;
        profile.validate()?;
        for invalid in [
            "--config",
            "bad/level",
            "extra:arg",
            "secret-value",
            "level\n",
        ] {
            profile.effort = invalid.into();
            assert!(profile.validate().is_err(), "{invalid}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn worker_binding_keeps_restrictions_but_not_the_leads_model_or_effort() -> Result<()> {
        let home = tempfile::tempdir()?;
        let project = "project";
        storage::atomic_json(
            &directory(home.path(), project).join("profiles.json"),
            &json!({"revision":"one","active":"Lead","profiles":[{
                "name":"Lead","role":"orchestrator","model":"provider/lead","effort":"high",
                "files":["src/a.rs","src/b.rs"],"concurrency":2
            }]}),
        )
        .await?;
        let mut context = LaunchContext {
            agent_id: "worker".into(),
            home: home.path().to_owned(),
            executable: PathBuf::new(),
            env: [(teams::PROJECT_CONTEXT.into(), project.into())].into(),
            mcp_servers: Value::Null,
            tool_catalog: Value::Null,
            tool_manifest: Value::Null,
            tool_executor: None,
            cancel: Default::default(),
        };
        let mut worker = Worker {
            role: Role::Implement,
            files: vec!["src/a.rs".into()],
        };
        worker.save(home.path(), project, "worker").await?;
        bind(&mut context, project).await?;
        let policy = Policy::get(&context)?.unwrap();
        assert!(policy.profile.model.is_empty() && policy.profile.effort.is_empty());
        assert_eq!(policy.profile.files, worker.files);
        assert_eq!(policy.profile.concurrency, 2);
        worker.files = vec!["src/outside.rs".into()];
        worker.save(home.path(), project, "worker").await?;
        assert!(bind(&mut context, project).await.is_err());
        assert!(Policy::get(&context)?.is_none());
        Ok(())
    }

    #[test]
    fn file_scoped_profile_does_not_promote_reviewers_or_verifiers_to_writers() {
        let mut policy: Policy = serde_json::from_value(json!({
            "profile":{"name":"Scoped","role":"orchestrator","files":["src/main.rs"]},
            "worker":"lead"
        }))
        .unwrap();
        assert!(policy.orchestrator());
        assert!(!policy.read_only());
        for role in [Role::Review, Role::Explore, Role::Verify] {
            policy.worker = Some(role);
            assert!(policy.read_only());
        }
        policy.worker = Some(Role::Implement);
        assert!(policy.restricted());
        assert!(!policy.orchestrator() && !policy.read_only());
        policy.profile.role = Mode::Review;
        assert!(policy.read_only());
    }

    #[test]
    fn worker_scope_forbids_aliases_and_traversal() {
        for invalid in [
            "../secret",
            "dir/./file",
            "~/id",
            "a\\b",
            "agent://Main",
            "/root",
            "a:1",
            "a/*.rs",
            ".git/config",
            "aux.txt",
        ] {
            assert!(validate_files(&[invalid.into()]).is_err(), "{invalid}");
        }
        assert!(validate_files(&["src".into(), "Src/lib.rs".into()]).is_err());
        assert!(validate_files(&["src/main.rs".into(), "src".into()]).is_err());
        validate_files(&["src/이름.rs".into(), "foo bar.txt".into()]).unwrap();
    }
}
