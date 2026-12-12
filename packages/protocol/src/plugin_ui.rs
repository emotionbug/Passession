//! Versioned, plain-data native extension UI. Validate at the worker and client
//! boundaries: serde checks the shape; these checks bound rendering and input.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::{MAX_SAFE_INTEGER, ProtocolError};

type Result<T, E = ProtocolError> = std::result::Result<T, E>;
pub const PAGE_SIZE: usize = 8;
const LABEL_LIMIT: usize = 120;
const BODY_LIMIT: usize = 1536;

fn require(valid: bool, field: &'static str) -> Result<()> {
    if valid {
        Ok(())
    } else {
        Err(ProtocolError::Invalid(field))
    }
}

pub fn valid_id(id: &str) -> bool {
    id.len() <= 80
        && id.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn valid_setting_id(id: &str) -> bool {
    id.len() <= 80
        && id.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn safe_text(value: &str, limit: usize, multiline: bool) -> bool {
    value.len() <= limit && !value.trim().is_empty() && !value.chars().any(|c| {
        (c.is_control() && !(multiline && matches!(c, '\n' | '\t')))
            || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Text {
    pub en: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ko: Option<String>,
}

impl Text {
    pub fn bilingual(en: impl Into<String>, ko: impl Into<String>) -> Self {
        Self {
            en: en.into(),
            ko: Some(ko.into()),
        }
    }

    pub fn localized(&self, locale: &str) -> &str {
        if locale == "ko" || locale.starts_with("ko-") {
            self.ko.as_deref().unwrap_or(&self.en)
        } else {
            &self.en
        }
    }

    fn validate(&self, limit: usize, multiline: bool) -> Result<()> {
        require(
            safe_text(&self.en, limit, multiline)
                && self
                    .ko
                    .as_deref()
                    .is_none_or(|s| safe_text(s, limit, multiline)),
            "plugin UI text",
        )
    }
}

impl From<&str> for Text {
    fn from(en: &str) -> Self {
        Self {
            en: en.into(),
            ko: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Tone {
    Neutral,
    Good,
    Warning,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Badge {
    pub text: Text,
    pub tone: Tone,
}

impl Badge {
    fn validate(&self) -> Result<()> {
        self.text.validate(72, false)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metric {
    pub label: Text,
    pub value: Text,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bar {
    pub label: Text,
    pub value: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Widget {
    Text { text: Text },
    Status { badge: Badge },
    Card { title: Text, rows: Vec<Metric> },
    Progress { label: Text, percent: u8 },
    Chart { title: Text, bars: Vec<Bar> },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Content {
    pub widgets: Vec<Widget>,
}

impl Content {
    pub fn validate(&self) -> Result<()> {
        require(self.widgets.len() <= 8, "plugin UI widget count")?;
        for widget in &self.widgets {
            match widget {
                Widget::Text { text } => text.validate(BODY_LIMIT, true)?,
                Widget::Status { badge } => badge.validate()?,
                Widget::Card { title, rows } => {
                    title.validate(LABEL_LIMIT, false)?;
                    require((1..=6).contains(&rows.len()), "plugin UI card row count")?;
                    for row in rows {
                        row.label.validate(LABEL_LIMIT, false)?;
                        row.value.validate(LABEL_LIMIT, false)?;
                    }
                }
                Widget::Progress { label, percent } => {
                    label.validate(LABEL_LIMIT, false)?;
                    require(*percent <= 100, "plugin UI progress percentage")?;
                }
                Widget::Chart { title, bars } => {
                    title.validate(LABEL_LIMIT, false)?;
                    require((1..=8).contains(&bars.len()), "plugin UI chart bar count")?;
                    for bar in bars {
                        bar.label.validate(LABEL_LIMIT, false)?;
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Action {
    /// Calls the contributing worker's `ui.action.<id>` with null. Returns `Content`.
    Rpc { id: String, label: Text },
    /// Copies plain text into the current session's local draft, never sending it.
    Draft { id: String, label: Text, text: Text },
}

impl Action {
    pub fn id(&self) -> &str {
        match self {
            Self::Rpc { id, .. } | Self::Draft { id, .. } => id,
        }
    }

    pub fn label(&self) -> &Text {
        match self {
            Self::Rpc { label, .. } | Self::Draft { label, .. } => label,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum SettingKind {
    Toggle,
    Integer { min: i64, max: i64 },
}

/// Public fields only. There is intentionally no free-text/credential binding.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setting {
    pub id: String,
    pub label: Text,
    pub control: SettingKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Scalar {
    Bool(bool),
    Integer(i64),
}

impl Setting {
    pub fn accepts(&self, value: Scalar) -> bool {
        match (self.control, value) {
            (SettingKind::Toggle, Scalar::Bool(_)) => true,
            (SettingKind::Integer { min, max }, Scalar::Integer(n)) => (min..=max).contains(&n),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsState {
    pub revision: String,
    pub values: BTreeMap<String, Scalar>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "status", rename_all = "camelCase")]
pub enum SettingsReply {
    Ready { state: SettingsState },
    Conflict,
    Invalid,
}

pub fn valid_revision(value: &str) -> bool {
    value == "missing"
        || (value.len() == 64
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Contribution {
    pub title: Text,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<Text>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<Badge>,
    /// The worker supplies current `Content` from `ui.view`. Opening the panel
    /// explicitly requests it; this is not a polling or subscription hook.
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub actions: Vec<Action>,
    #[serde(default)]
    pub settings: Vec<Setting>,
}

impl Contribution {
    pub fn validate(&self) -> Result<()> {
        self.title.validate(LABEL_LIMIT, false)?;
        if let Some(description) = &self.description {
            description.validate(BODY_LIMIT, true)?;
        }
        if let Some(badge) = &self.badge {
            badge.validate()?;
        }
        require(
            self.live || !self.actions.is_empty() || !self.settings.is_empty(),
            "empty plugin UI",
        )?;
        require(
            self.actions.len() <= 8 && self.settings.len() <= 8,
            "plugin UI control count",
        )?;
        let mut ids = BTreeSet::new();
        for action in &self.actions {
            require(
                valid_id(action.id()) && ids.insert(action.id()),
                "plugin UI action ID",
            )?;
            action.label().validate(LABEL_LIMIT, false)?;
            if let Action::Draft { text, .. } = action {
                text.validate(BODY_LIMIT, true)?;
            }
        }
        ids.clear();
        for setting in &self.settings {
            require(
                valid_setting_id(&setting.id) && ids.insert(&setting.id),
                "plugin UI setting ID",
            )?;
            setting.label.validate(LABEL_LIMIT, false)?;
            if let SettingKind::Integer { min, max } = setting.control {
                require(
                    min <= max
                        && min.unsigned_abs() <= MAX_SAFE_INTEGER
                        && max.unsigned_abs() <= MAX_SAFE_INTEGER,
                    "plugin UI setting range",
                )?;
            }
        }
        Ok(())
    }

    pub fn validate_settings(&self, state: &SettingsState) -> Result<()> {
        require(
            valid_revision(&state.revision),
            "plugin UI setting revision",
        )?;
        require(
            state.values.len() == self.settings.len()
                && self.settings.iter().all(|field| {
                    state
                        .values
                        .get(&field.id)
                        .is_some_and(|value| field.accepts(*value))
                }),
            "plugin UI setting values",
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Entry {
    pub plugin_id: String,
    pub generation: String,
    pub ui: Contribution,
}

#[derive(Debug, Deserialize)]
pub struct Catalog {
    pub entries: Vec<Entry>,
    pub next: Option<String>,
}

impl Catalog {
    pub fn parse(value: &serde_json::Value) -> Option<Self> {
        let catalog = Self::deserialize(value).ok()?;
        let valid = catalog.entries.len() <= PAGE_SIZE
            && catalog
                .entries
                .windows(2)
                .all(|p| p[0].plugin_id < p[1].plugin_id)
            && catalog.entries.iter().all(|entry| {
                valid_id(&entry.plugin_id)
                    && entry.generation.len() == 36
                    && entry
                        .generation
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() || b == b'-')
                    && entry.ui.validate().is_ok()
            })
            && catalog.next.as_ref().is_none_or(|next| {
                catalog.entries.len() == PAGE_SIZE
                    && catalog
                        .entries
                        .last()
                        .is_some_and(|entry| &entry.plugin_id == next)
            });
        valid.then_some(catalog)
    }
}

impl Content {
    pub fn parse(value: &serde_json::Value) -> Option<Self> {
        let content = Self::deserialize(value).ok()?;
        content.validate().ok()?;
        Some(content)
    }
}

impl SettingsReply {
    pub fn parse(value: &serde_json::Value) -> Option<Self> {
        Self::deserialize(value).ok()
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "kind", rename_all = "camelCase")]
pub enum Interaction {
    View,
    Run {
        id: String,
    },
    ReadSettings,
    SaveSetting {
        id: String,
        value: Scalar,
        revision: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plugin_ui_data_rejects_injected_callbacks_and_unsafe_presentation() {
        let widget = json!({"kind":"text","text":{"en":"Hello"},"onClick":"other.plugin"});
        assert!(serde_json::from_value::<Widget>(widget).is_err());
        let chart = Content {
            widgets: vec![Widget::Chart {
                title: "Counters".into(),
                bars: vec![],
            }],
        };
        assert!(chart.validate().is_err());
        let text = Content {
            widgets: vec![Widget::Text {
                text: "hello\u{202e}world".into(),
            }],
        };
        assert!(text.validate().is_err());
        assert!(
            Text::bilingual("Hello", "안녕\n세계")
                .validate(BODY_LIMIT, true)
                .is_ok()
        );
    }

    #[test]
    fn plugin_ui_settings_reject_undeclared_or_out_of_range_fields() {
        let ui = Contribution {
            title: "Test".into(),
            description: None,
            badge: None,
            live: false,
            actions: vec![],
            settings: vec![Setting {
                id: "limit".into(),
                label: "Limit".into(),
                control: SettingKind::Integer { min: 1, max: 10 },
            }],
        };
        let mut values = SettingsState {
            revision: "missing".into(),
            values: BTreeMap::from([("limit".into(), Scalar::Integer(10))]),
        };
        ui.validate_settings(&values).unwrap();
        values.values.insert("hidden".into(), Scalar::Bool(true));
        assert!(ui.validate_settings(&values).is_err());
        values.values.remove("hidden");
        values.values.insert("limit".into(), Scalar::Integer(11));
        assert!(ui.validate_settings(&values).is_err());
    }
}
