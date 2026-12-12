//! The versioned, portable part of a project team. Host/project identity and
//! runtime activation are deliberately not importable.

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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    #[default]
    Default,
    Low,
    Medium,
    High,
    Xhigh,
}

impl Effort {
    pub const ALL: [Self; 5] = [
        Self::Default,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }

    pub fn selection(self) -> Option<&'static str> {
        (self != Self::Default).then(|| self.id())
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
        use Effort::*;
        let (limit, efforts) = match preset {
            Preset::Economy => (1, [Default, Low, Low, Low, Low]),
            Preset::Balanced => (2, [Default, Low, Medium, Medium, Low]),
            Preset::Quality => (4, [High, Medium, High, High, High]),
        };
        self.max_concurrent = limit;
        for (role, effort) in Role::ALL.into_iter().zip(efforts) {
            self.role_mut(role).effort = effort;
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
