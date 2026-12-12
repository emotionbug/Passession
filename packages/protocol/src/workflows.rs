//! Native workflow template and durable run snapshots.

use serde::{Deserialize, Serialize};

pub const FEATURE: &str = "automationWorkflows";
pub const MAX_STEPS: usize = 16;
pub const MAX_WORKFLOWS: usize = 24;
pub const MAX_NAME_BYTES: usize = 160;
pub const MAX_PROVIDER_BYTES: usize = 96;
pub const MAX_MODEL_BYTES: usize = 256;
pub const MAX_PROMPT_BYTES: usize = 8192;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStep {
    pub provider: String,
    pub model: Option<String>,
    pub prompt: String,
    pub require_approval: bool,
}

impl Default for WorkflowStep {
    fn default() -> Self {
        Self {
            provider: "omp".into(),
            model: None,
            prompt: String::new(),
            require_approval: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowDefinition {
    pub name: String,
    pub steps: Vec<WorkflowStep>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowAction {
    Start,
    Approve,
    Stop,
    Retry,
    Delete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowPhase {
    Ready,
    AwaitingApproval,
    Running,
    Stopping,
    StopFailed,
    Failed,
    Interrupted,
    Stopped,
    Succeeded,
}

impl WorkflowPhase {
    pub fn active(self) -> bool {
        matches!(
            self,
            Self::Ready | Self::AwaitingApproval | Self::Running | Self::Stopping
        )
    }

    pub fn retryable(self) -> bool {
        matches!(self, Self::Failed | Self::Interrupted | Self::Stopped)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowAttempt {
    pub agent_id: String,
    pub output: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRun {
    pub id: String,
    pub phase: WorkflowPhase,
    pub steps: Vec<WorkflowStep>,
    pub completed: Vec<WorkflowAttempt>,
    pub current: Option<WorkflowAttempt>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Workflow {
    pub id: String,
    pub workspace_id: String,
    pub cwd: String,
    pub revision: u64,
    pub definition: WorkflowDefinition,
    pub run: Option<WorkflowRun>,
}
