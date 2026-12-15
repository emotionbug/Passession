//! The versioned, portable part of a project team. Host/project identity and
//! runtime activation are deliberately not importable.

use crate::providers::valid_omp_effort;
use serde::{Deserialize, Serialize};

pub const MAX_DOCUMENT_BYTES: usize = 64 * 1024;
pub const MAX_CONCURRENT: u8 = 16;
pub const MAX_INSTRUCTIONS: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Lead,
    Explore,
    Implement,
    Review,
    Verify,
}

impl Role {
    pub const ALL: [Self; 5] = [
        Self::Lead,
        Self::Explore,
        Self::Implement,
        Self::Review,
        Self::Verify,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Lead => "lead",
            Self::Explore => "explore",
            Self::Implement => "implement",
            Self::Review => "review",
            Self::Verify => "verify",
        }
    }

    pub fn brief(self) -> &'static str {
        match self {
            Self::Lead => "Coordinate the work, define ownership, and reconcile the results.",
            Self::Explore => {
                "Investigate the relevant code and report findings without editing it."
            }
            Self::Implement => "Make the assigned change and report what changed.",
            Self::Review => {
                "Review the changes for defects and report actionable findings without editing."
            }
            Self::Verify => {
                "Run focused verification and report what passed, failed, or was not checked."
            }
        }
    }
}

/// Version 1 stores the provider's ID verbatim, reserving "default" for no override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Effort(pub String);

impl Default for Effort {
    fn default() -> Self {
        Self("default".into())
    }
}

impl Effort {
    pub fn selection(&self) -> Option<&str> {
        (self.0 != "default").then_some(self.0.as_str())
    }
}

#[derive(Clone, Copy)]
pub enum Preset {
    Economy,
    Balanced,
    Quality,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub model: String,
    pub effort: Effort,
    pub instructions: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Team {
    pub version: u8,
    pub max_concurrent: u8,
    pub lead: Assignment,
    pub explore: Assignment,
    pub implement: Assignment,
    pub review: Assignment,
    pub verify: Assignment,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidTeam {
    #[error("Unsupported team document version")]
    Version,
    #[error("Team concurrency must be between 1 and {MAX_CONCURRENT}")]
    Concurrency,
    #[error("Invalid model selector for {0:?}")]
    Model(Role),
    #[error("Invalid effort ID for {0:?}")]
    Effort(Role),
    #[error("Instructions for {0:?} are too large or contain a control character")]
    Instructions(Role),
}

impl Default for Team {
    fn default() -> Self {
        let mut team = Self {
            version: 1,
            max_concurrent: 1,
            lead: Assignment::default(),
            explore: Assignment::default(),
            implement: Assignment::default(),
            review: Assignment::default(),
            verify: Assignment::default(),
        };
        team.preset(Preset::Balanced);
        team
    }
}

impl Team {
    pub fn role(&self, role: Role) -> &Assignment {
        match role {
            Role::Lead => &self.lead,
            Role::Explore => &self.explore,
            Role::Implement => &self.implement,
            Role::Review => &self.review,
            Role::Verify => &self.verify,
        }
    }

    pub fn role_mut(&mut self, role: Role) -> &mut Assignment {
        match role {
            Role::Lead => &mut self.lead,
            Role::Explore => &mut self.explore,
            Role::Implement => &mut self.implement,
            Role::Review => &mut self.review,
            Role::Verify => &mut self.verify,
        }
    }

    /// Presets change effort and fan-out; they never discard instructions or a model choice.
    pub fn preset(&mut self, preset: Preset) {
        let (limit, efforts) = match preset {
            Preset::Economy => (1, ["default", "low", "low", "low", "low"]),
            Preset::Balanced => (2, ["default", "low", "medium", "medium", "low"]),
            Preset::Quality => (4, ["high", "medium", "high", "high", "high"]),
        };
        self.max_concurrent = limit;
        for (role, effort) in Role::ALL.into_iter().zip(efforts) {
            effort.clone_into(&mut self.role_mut(role).effort.0);
        }
    }

    pub fn validate(&self) -> Result<(), InvalidTeam> {
        if self.version != 1 {
            return Err(InvalidTeam::Version);
        }
        if !(1..=MAX_CONCURRENT).contains(&self.max_concurrent) {
            return Err(InvalidTeam::Concurrency);
        }
        for role in Role::ALL {
            let assignment = self.role(role);
            let model = &assignment.model;
            if model.len() > 256
                || model.starts_with('-')
                || model.contains([',', '*', '?', '[', ']'])
                || model.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(InvalidTeam::Model(role));
            }
            if let Some(id) = assignment.effort.selection()
                && !valid_omp_effort(id)
            {
                return Err(InvalidTeam::Effort(role));
            }
            if assignment.instructions.len() > MAX_INSTRUCTIONS
                || assignment
                    .instructions
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
            {
                return Err(InvalidTeam::Instructions(role));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn team_v1_keeps_provider_efforts_and_rejects_non_identifiers() {
        let mut doc = json!(Team::default());
        assert_eq!(doc["version"], 1);
        assert_eq!(doc["lead"]["effort"], "default");
        doc["review"]["effort"] = json!("deep-v2");
        let team: Team = serde_json::from_value(doc.clone()).unwrap();
        team.validate().unwrap();
        assert_eq!(team.lead.effort.selection(), None);
        assert_eq!(team.review.effort.selection(), Some("deep-v2"));
        assert_eq!(json!(team), doc);
        for id in ["", "--config", "high\nmodel: evil", "high medium"] {
            doc["review"]["effort"] = json!(id);
            let team: Team = serde_json::from_value(doc.clone()).unwrap();
            assert_eq!(team.validate(), Err(InvalidTeam::Effort(Role::Review)));
        }
    }
}
