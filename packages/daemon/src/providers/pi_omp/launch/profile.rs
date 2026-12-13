use super::{Assets, private_write};
use crate::agent::{
    profiles::{Mode, Policy},
    teams,
};
use anyhow::{Context, Result, ensure};
use psess_protocol::agent_team::Role;
use serde_json::json;
use std::{collections::BTreeMap, fmt::Write as _, path::PathBuf};

impl Policy {
    pub(super) fn team_roles(&self) -> &'static [Role] {
        if !self.orchestrator() {
            &Role::ALL
        } else if self.profile.files.is_empty() {
            &[Role::Explore, Role::Implement, Role::Review, Role::Verify]
        } else {
            &[Role::Explore, Role::Review]
        }
    }

    fn tools_and_brief(&self) -> (&'static str, &'static str) {
        if self.orchestrator() {
            return (
                "read,grep,glob,task,wait",
                "Pure Orchestrator: inspect, delegate disjoint scopes and review results. No direct edits, commands or second lead.",
            );
        }
        if self.restricted() {
            // Only Implement can own a managed file assignment. An inherited
            // project file list cannot turn a review or verification into one.
            if !self.read_only() && matches!(self.worker, None | Some(Role::Implement)) {
                return (
                    "read,grep,glob,write",
                    "Read each existing file first. Write whole files only at the exact assigned paths. No shell, patches or delegation.",
                );
            }
            return (
                "read,grep,glob",
                "Inspect and report findings only. No edits, commands or delegation.",
            );
        }
        if self.worker.is_some() {
            // A managed assignment already carries the role brief in its initial prompt.
            return ("", "");
        }
        match self.profile.role {
            Mode::Minimal => (
                "read,grep,glob,write,edit",
                "Use the minimum tools necessary for the request.",
            ),
            Mode::Development => ("", "Implement and verify focused changes."),
            Mode::Research => (
                "read,grep,glob,web_search",
                "Research the question, cite sources and separate evidence from inference.",
            ),
            Mode::Autonomous => (
                "",
                "Work through the approved scope independently. Stop for decisions, new permissions or out-of-scope work.",
            ),
            _ => ("", ""),
        }
    }

    pub(super) fn settings(
        &self,
        assets: &Assets,
        argv: &mut Vec<String>,
        prompt: &mut String,
    ) -> Result<()> {
        let p = &self.profile;
        let has_flag = |flag: &str| argv.iter().any(|arg| arg.split('=').next() == Some(flag));
        ensure!(
            !has_flag("--"),
            "OMP profile flags would be ignored after --"
        );
        if self.restricted() {
            ensure!(
                ![
                    "--extension",
                    "-e",
                    "--hook",
                    "--plugin-dir",
                    "--tools",
                    "--cwd"
                ]
                .into_iter()
                .any(&has_flag),
                "Restricted OMP roles require a command without custom extensions, cwd or tool flags"
            );
        }
        if matches!(p.role, Mode::Minimal | Mode::Research) && self.worker.is_none() {
            ensure!(
                !has_flag("--tools"),
                "Cannot replace the OMP provider's own tool selection"
            );
        }
        if p.mcp.is_some() && !self.restricted() {
            ensure!(
                !has_flag("--only-mcp"),
                "Cannot replace the OMP provider's own MCP allow-list"
            );
        }
        if !p.skills || !p.skill_names.is_empty() {
            ensure!(
                !has_flag("--skill") && !has_flag("--skills"),
                "OMP command already supplies explicit skills"
            );
        }
        if !p.skill_names.is_empty() && p.skills {
            ensure!(
                !has_flag("--no-skills"),
                "Skills are disabled by the OMP command"
            );
        }
        let mut overlay = json!({});
        if p.context > 0 {
            overlay["compaction"] =
                json!({"enabled":true,"thresholdTokens":p.context,"modelThresholdsEnabled":false});
        }
        if p.requests > 0 {
            overlay["task"]["softRequestBudget"] = json!(p.requests);
        }
        if p.concurrency > 0 {
            overlay["task"]["maxConcurrency"] = json!(p.concurrency);
        }
        if self.restricted() {
            argv.push("--no-lsp".into());
            // A speculative spawn can run before the tool_call guard sees the batch.
            overlay["task"]["speculativeLaunch"] = json!(false);
            overlay["task"]["perCallModel"] = json!("off");
            overlay["task"]["enableEffort"] = json!(false);
            overlay["eval"]["tools"]["enabled"] = json!(false);
        }
        if overlay.as_object().is_some_and(|map| !map.is_empty()) {
            let file = assets
                .directory
                .path()
                .join(format!("profile-{}.yml", uuid::Uuid::new_v4()));
            // JSON is a YAML subset. No scalar interpolation in overlays.
            private_write(&file, &serde_json::to_vec(&overlay)?)?;
            argv.extend([
                "--config".into(),
                file.to_str().context("Invalid OMP overlay path")?.into(),
            ]);
        }
        if !p.skills {
            argv.push("--no-skills".into());
        } else if !p.skill_names.is_empty() {
            argv.extend(["--skills".into(), p.skill_names.join(",")]);
        }
        if self.restricted() || p.mcp.is_some() {
            // In 19.5 an empty --only-mcp means *all* servers. Match an unconfigured,
            // per-launch random server name rather than accidentally enabling discovery.
            let names = match p.mcp.as_deref() {
                Some(names) if !names.is_empty() && !self.restricted() => names.join(","),
                _ => format!("passession-none-{}", uuid::Uuid::new_v4().simple()),
            };
            argv.extend(["--only-mcp".into(), names]);
        }
        let (tools, brief) = self.tools_and_brief();
        if !tools.is_empty() {
            argv.extend(["--tools".into(), tools.into()]);
        }
        let instructions = p.instructions.trim();
        if brief.is_empty() && p.files.is_empty() && p.budget == 0 && instructions.is_empty() {
            return Ok(());
        }
        if !prompt.is_empty() {
            prompt.push_str("\n\n");
        }
        if !brief.is_empty() {
            writeln!(prompt, "Passession OMP profile: {brief}")?;
        }
        if !p.files.is_empty() {
            writeln!(
                prompt,
                "Assigned files: {}",
                serde_json::to_string(&p.files)?
            )?;
            if self.orchestrator() {
                prompt.push_str("Native tasks may only inspect. Ask the user to start a linked Implement assignment for edits.\n");
            }
        }
        if p.budget != 0 {
            writeln!(
                prompt,
                "Advisory task budget: USD {}. Stop and ask before exceeding it; report if no reliable cost is available.",
                p.budget
            )?;
        }
        if !instructions.is_empty() {
            write!(prompt, "Profile instructions: {instructions}")?;
        }
        Ok(())
    }

    pub(super) fn extension(
        &self,
        assets: &Assets,
        project: &str,
        team_roles: &[Role],
    ) -> Result<PathBuf> {
        let mut workers = BTreeMap::new();
        if self.orchestrator() {
            if team_roles.is_empty() {
                workers.insert("scout".to_owned(), "scout");
                if self.profile.files.is_empty() {
                    workers.insert("task".to_owned(), "task");
                }
            } else {
                for &role in team_roles {
                    workers.insert(teams::role_name(project, role), role.id());
                }
            }
        }
        let tools = self.tools_and_brief().0.split(',').collect::<Vec<_>>();
        let mut gate = json!({"workers":workers,"tools":tools});
        if tools.contains(&"write") {
            gate["files"] = json!(self.profile.files);
        }
        let path = assets
            .directory
            .path()
            .join(format!("guard-{}.mjs", uuid::Uuid::new_v4()));
        let code = include_str!("../omp-integration.mjs")
            .replace(
                "__PSESS_ACCOUNT_COMMAND__",
                assets
                    .account_command
                    .as_deref()
                    .context("OMP extension missing")?,
            )
            .replace(
                "/*__PSESS_PROJECT__*/ false",
                if self.project_approvals() {
                    "true"
                } else {
                    "false"
                },
            )
            .replace("/*__PSESS_POLICY__*/ null", &serde_json::to_string(&gate)?);
        private_write(&path, code.as_bytes())?;
        Ok(path)
    }
}
