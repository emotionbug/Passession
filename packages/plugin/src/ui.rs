//! Declare native UI without shipping client code. Register `ui.view` for live
//! widgets and `ui.action.<id>` for each RPC action with [`Plugin::rpc`]. These
//! handlers receive null; return serialized [`Content`]. Session paths, history,
//! drafts and credentials are not part of this surface. Draft actions are local
//! to the client and never call your executable.

pub use paseo_protocol::plugin_ui::{
    Action, Badge, Bar, Content, Contribution, Metric, Setting, SettingKind, Text, Tone, Widget,
};
use paseo_protocol::plugin_ui::{
    Interaction, Scalar, SettingsReply, SettingsState, valid_revision,
};
use serde_json::{Value, json};

use crate::{Plugin, Result, anyhow, ensure};

impl Plugin {
    /// Declare at most one panel per installation. When binding settings, pass
    /// the ID of an existing settings document. Only explicitly listed public
    /// booleans and integers are returned; saving one preserves all other keys.
    pub fn ui(&mut self, ui: Contribution, settings_document: Option<&str>) -> Result<&mut Self> {
        ensure!(self.ui.is_none(), "Plugin UI already registered");
        ui.validate()?;
        if ui.live {
            ensure!(self.methods.contains_key("ui.view"), "Missing ui.view RPC");
        }
        for action in &ui.actions {
            if let Action::Rpc { id, .. } = action {
                let method = format!("ui.action.{id}");
                ensure!(self.methods.contains_key(&method), "Missing {method} RPC");
            }
        }
        ensure!(
            ui.settings.is_empty() == settings_document.is_none(),
            "Declare public fields and a settings document together"
        );
        if let Some(id) = settings_document {
            let settings = self
                .settings
                .iter()
                .find(|doc| doc.id() == id)
                .cloned()
                .ok_or_else(|| anyhow!("UI settings document is not registered"))?;
            let public = std::sync::Arc::<[Setting]>::from(ui.settings.clone());
            self.rpc("ui.settings", move |input, _| {
                let (settings, public) = (settings.clone(), public.clone());
                async move {
                    let request = serde_json::from_value(input)?;
                    if !matches!(
                        &request,
                        Interaction::ReadSettings | Interaction::SaveSetting { .. }
                    ) {
                        return Err(anyhow!("Unknown UI settings operation"));
                    }
                    let mut snapshot = settings.read().await?;
                    if snapshot["status"] != "ready" {
                        return Ok(json!(SettingsReply::Invalid));
                    }
                    if let Interaction::SaveSetting {
                        id,
                        value,
                        revision,
                    } = request
                    {
                        ensure!(
                            valid_revision(&revision)
                                && public
                                    .iter()
                                    .any(|field| { field.id == id && field.accepts(value) }),
                            "Invalid UI setting"
                        );
                        if snapshot["revision"] != revision {
                            return Ok(json!(SettingsReply::Conflict));
                        }
                        let mut values = snapshot["values"].take();
                        values
                            .as_object_mut()
                            .ok_or_else(|| anyhow!("Invalid settings document"))?
                            .insert(id, json!(value));
                        snapshot = settings.write(&revision, values).await?;
                        match snapshot["status"].as_str() {
                            Some("saved") => {}
                            Some("conflict") => return Ok(json!(SettingsReply::Conflict)),
                            _ => return Ok(json!(SettingsReply::Invalid)),
                        }
                    }
                    Ok(json!(visible_settings(&public, &snapshot)?))
                }
            })?;
        }
        self.ui = Some(ui);
        Ok(self)
    }
}

fn visible_settings(public: &[Setting], snapshot: &Value) -> Result<SettingsReply> {
    let values = public
        .iter()
        .map(|field| {
            let value: Scalar = serde_json::from_value(snapshot["values"][&field.id].clone())?;
            ensure!(field.accepts(value), "UI setting is out of range");
            Ok((field.id.clone(), value))
        })
        .collect::<Result<_>>()?;
    let revision = snapshot["revision"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing settings revision"))?;
    Ok(SettingsReply::Ready {
        state: SettingsState {
            revision: revision.to_owned(),
            values,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_ui_does_not_publish_private_settings() {
        let fields = [Setting {
            id: "limit".into(),
            label: "Limit".into(),
            control: SettingKind::Integer { min: 1, max: 10 },
        }];
        let reply = visible_settings(
            &fields,
            &json!({"revision":"missing","values":{
                "token":"private", "private-toggle":true, "limit":3
            }}),
        )
        .unwrap();
        assert_eq!(
            json!(reply),
            json!({"status":"ready","state":{
                "revision":"missing","values":{"limit":3}
            }})
        );
    }
}
