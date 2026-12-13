//! A PanelTarget pins host, directory, cwd and session ID. Long-lived sheets
//! also bind their reads and approvals to one connection and session incarnation.
use super::{inbox, project};
use crate::{common::PanelTarget, shell::hosts};
use paseo_gui_core::CoreState;
use serde_json::Value;

#[cfg_attr(test, derive(Default))]
pub(in super::super) struct Session {
    pub generation: u64,
    pub project: String,
    pub root: String,
    pub provider: String,
    pub created: String,
}

impl Session {
    pub fn new(state: &CoreState, target: &PanelTarget) -> Option<Self> {
        let (host, agent) = inbox::session_owner(state, target)?;
        let session = Self::capture(host, target, agent)?;
        if target.cwd.is_empty()
            || session.project.is_empty()
            || session.root.is_empty()
            || session.provider.is_empty()
            || session.created.is_empty()
        {
            return None;
        }
        Some(session)
    }

    // A history checkpoint can have no live session or workspace row, and
    // independent review also serves unlinked sessions. Pin absence as well.
    pub fn capture(host: hosts::Host<'_>, target: &PanelTarget, agent: &Value) -> Option<Self> {
        let workspace = host.workspace(&target.workspace_id);
        if host.0["live"] != true || workspace.is_some_and(|w| !w["archivingAt"].is_null()) {
            return None;
        }
        Some(Self {
            generation: host.0["connectionGeneration"].as_u64()?,
            project: project(host, target).unwrap_or_default().to_owned(),
            root: workspace
                .and_then(|w| w["workspaceDirectory"].as_str())
                .unwrap_or_default()
                .to_owned(),
            provider: agent["provider"].as_str().unwrap_or_default().to_owned(),
            created: agent["createdAt"].as_str().unwrap_or_default().to_owned(),
        })
    }

    pub fn matches(&self, host: hosts::Host<'_>, target: &PanelTarget, agent: &Value) -> bool {
        let workspace = host.workspace(&target.workspace_id);
        host.0["live"] == true
            && host.0["connectionGeneration"] == self.generation
            && project(host, target).unwrap_or_default() == self.project
            && workspace.is_none_or(|w| w["archivingAt"].is_null())
            && workspace
                .and_then(|w| w["workspaceDirectory"].as_str())
                .unwrap_or_default()
                == self.root
            && agent["provider"].as_str().unwrap_or_default() == self.provider
            && agent["createdAt"].as_str().unwrap_or_default() == self.created
    }

    pub fn live<'a>(
        &self,
        state: &'a CoreState,
        target: &PanelTarget,
    ) -> Option<(hosts::Host<'a>, &'a Value)> {
        let (host, agent) = inbox::session_owner(state, target)?;
        self.matches(host, target, agent).then_some((host, agent))
    }
}
