use super::{Assets, private_write};
use crate::agent::{
    profiles::{Mode, Policy},
    teams,
};
use anyhow::{Context, Result, ensure};
use paseo_protocol::agent_team::Role;
use serde_json::json;
use std::{fmt::Write as _, path::PathBuf};

impl Policy {
    pub(super) fn exclusive_extension(&self) -> bool {
        self.restricted() && !self.orchestrator()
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
                !["--extension", "-e", "--hook", "--tools", "--cwd"]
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
            overlay["task"]["speculativeLaunch"] = json!(false);
            overlay["task"]["perCallModel"] = json!("off");
            overlay["task"]["enableEffort"] = json!(false);
            if self.orchestrator() {
                argv.push("--no-extensions".into());
            }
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
        let (tools, brief) = if self.read_only() {
            (
                "read,grep,glob",
                "Read-only review: inspect and report findings; do not modify files or run commands.",
            )
        } else if self.orchestrator() {
            (
                "read,grep,glob,task,wait",
                "Pure Orchestrator: analyze, assign disjoint scopes to workers, review results and decide. Never edit or execute commands yourself. Use only the listed team when enabled; otherwise use task or scout. Do not delegate to a second lead.",
            )
        } else if !p.files.is_empty() {
            (
                "read,grep,glob,write",
                "File-scoped worker: read before changing an existing file. Use write with a complete file and its exact assigned relative path. Shell, patch and delegation are unavailable.",
            )
        } else if let Some(role) = self.worker {
            ("", role.brief())
        } else {
            match p.role {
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
                _ => ("", "Follow the user's approved scope."),
            }
        };
        if !tools.is_empty() {
            argv.extend(["--tools".into(), tools.into()]);
        }
        writeln!(prompt, "\n\nPassession OMP profile: {brief}")?;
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
        prompt.push_str(&p.instructions);
        Ok(())
    }

    pub(super) fn extension(
        &self,
        assets: &Assets,
        project: &str,
        team_enabled: bool,
    ) -> Result<PathBuf> {
        let mut workers = Vec::new();
        if self.orchestrator() {
            if team_enabled {
                for role in Role::ALL {
                    if role == Role::Lead
                        || (!self.profile.files.is_empty()
                            && !matches!(role, Role::Explore | Role::Review))
                    {
                        continue;
                    }
                    workers.push(teams::role_name(project, role));
                }
            } else {
                workers.push("scout".into());
                if self.profile.files.is_empty() {
                    workers.push("task".into());
                }
            }
        }
        let gate = json!({"workers":workers,"files":self.profile.files,
            "writer":!self.orchestrator() && !self.read_only() && !self.profile.files.is_empty()});
        let path = assets
            .directory
            .path()
            .join(format!("guard-{}.mjs", uuid::Uuid::new_v4()));
        let code = include_str!("../omp-integration.mjs")
            .replace(
                "__PASEO_ACCOUNT_COMMAND__",
                assets
                    .account_command
                    .as_deref()
                    .context("OMP extension missing")?,
            )
            .replace("/*__PASEO_POLICY__*/ null", &serde_json::to_string(&gate)?);
        private_write(&path, code.as_bytes())?;
        Ok(path)
    }
}
