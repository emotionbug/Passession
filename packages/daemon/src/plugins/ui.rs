//! Native extension UI admission. A displayed action is tied to the exact
//! loaded worker generation. No session context is sent across this boundary.

use super::*;
use paseo_protocol::plugin_ui::{
    Action, Content, Contribution, Interaction, PAGE_SIZE, SettingsReply, valid_id, valid_revision,
};
use serde::Deserialize;

pub(super) fn registration(metadata: &Value) -> Result<Option<Contribution>> {
    let Some(value) = metadata.get("ui") else {
        return Ok(None);
    };
    let ui = Contribution::deserialize(value).context("Invalid plugin UI registration")?;
    ui.validate()?;
    let has_method = |method: &str| {
        metadata["methods"]
            .as_array()
            .is_some_and(|methods| methods.iter().any(|m| m == method))
    };
    if ui.live && !has_method("ui.view") {
        bail!("Plugin UI live widgets require ui.view");
    }
    if !ui.settings.is_empty() && !has_method("ui.settings") {
        bail!("Plugin UI settings require ui.settings");
    }
    for action in &ui.actions {
        if let Action::Rpc { id, .. } = action
            && !has_method(&format!("ui.action.{id}"))
        {
            bail!("Plugin UI action is missing its same-worker RPC: {id}");
        }
    }
    Ok(Some(ui))
}

fn method(ui: &Contribution, interaction: &Interaction) -> Result<std::borrow::Cow<'static, str>> {
    Ok(match interaction {
        Interaction::View if ui.live => "ui.view".into(),
        Interaction::Run { id }
            if ui.actions.iter().any(
                |action| matches!(action, Action::Rpc { id: action_id, .. } if action_id == id),
            ) =>
        {
            format!("ui.action.{id}").into()
        }
        Interaction::ReadSettings if !ui.settings.is_empty() => "ui.settings".into(),
        Interaction::SaveSetting {
            id,
            value,
            revision,
        } if valid_revision(revision)
            && ui
                .settings
                .iter()
                .any(|field| field.id == *id && field.accepts(*value)) =>
        {
            "ui.settings".into()
        }
        _ => bail!("Plugin UI interaction is not declared"),
    })
}

impl PluginService {
    pub(super) fn ui_list(&self, after: Option<&str>) -> Result<Value> {
        if after.is_some_and(|id| !valid_id(id)) {
            bail!("Invalid plugin UI cursor");
        }
        let loaded = self.loaded.read().unwrap();
        use std::ops::Bound::{Excluded, Unbounded};
        let mut available = loaded
            .range::<str, _>((after.map_or(Unbounded, Excluded), Unbounded))
            .filter_map(|(id, plugin)| {
                let ui = plugin.ui.as_deref()?;
                plugin.worker.as_ref().filter(|worker| worker.is_live())?;
                Some((id, &plugin.generation, ui))
            });
        let entries: Vec<_> = available
            .by_ref()
            .take(PAGE_SIZE)
            .map(|(id, generation, ui)| json!({"pluginId":id,"generation":generation,"ui":ui}))
            .collect();
        let mut payload = json!({"entries":entries});
        if available.next().is_some() {
            payload["next"] = payload["entries"][PAGE_SIZE - 1]["pluginId"].clone();
        }
        Ok(payload)
    }

    pub(super) async fn ui_interact(
        &self,
        message: &Value,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let id = message["pluginId"]
            .as_str()
            .filter(|id| valid_id(id))
            .context("Invalid plugin UI ID")?;
        let generation = message["generation"]
            .as_str()
            .context("Missing plugin UI generation")?;
        let interaction = Interaction::deserialize(&message["interaction"])
            .context("Invalid plugin UI interaction")?;
        let stale = || anyhow!("This extension changed or stopped. Reopen Extensions to refresh.");
        let (ui, worker) = {
            let loaded = self.loaded.read().unwrap();
            let plugin = loaded
                .get(id)
                .filter(|plugin| plugin.generation == generation)
                .ok_or_else(stale)?;
            let worker = plugin
                .worker
                .as_ref()
                .filter(|worker| worker.is_live())
                .ok_or_else(stale)?;
            (plugin.ui.clone().ok_or_else(stale)?, worker.clone())
        };
        let method = method(&ui, &interaction)?;
        let setting = matches!(
            &interaction,
            Interaction::ReadSettings | Interaction::SaveSetting { .. }
        );
        let input = if setting {
            json!(interaction)
        } else {
            Value::Null
        };
        let output = worker.request(json!({"type":"invoke","method":method.as_ref(),"input":input}), cancel)
            .await.map_err(|_| anyhow!("Extension request failed. Refresh the extension and inspect the host plugin logs."))?;
        if self
            .loaded
            .read()
            .unwrap()
            .get(id)
            .is_none_or(|plugin| plugin.generation != generation)
        {
            return Err(stale());
        }
        if setting {
            let reply: SettingsReply =
                serde_json::from_value(output).context("Invalid extension settings response")?;
            if let SettingsReply::Ready { state } = &reply {
                ui.validate_settings(state)?;
            }
            Ok(serde_json::to_value(reply)?)
        } else {
            let content: Content =
                serde_json::from_value(output).context("Invalid extension widget response")?;
            content.validate()?;
            Ok(serde_json::to_value(content)?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_protocol::plugin_ui::{Scalar, Setting, SettingKind};

    #[test]
    fn plugin_ui_only_dispatches_declared_same_worker_operations() {
        let contribution = Contribution {
            title: "Inspector".into(),
            description: None,
            badge: None,
            live: false,
            actions: vec![
                Action::Draft {
                    id: "draft".into(),
                    label: "Draft".into(),
                    text: "Prompt".into(),
                },
                Action::Rpc {
                    id: "counts".into(),
                    label: "Counts".into(),
                },
            ],
            settings: vec![Setting {
                id: "limit".into(),
                label: "Limit".into(),
                control: SettingKind::Integer { min: 1, max: 10 },
            }],
        };
        assert!(
            registration(&json!({"ui":contribution,"methods":["ui.settings","foreign.counts"]}))
                .is_err()
        );
        assert!(
            registration(&json!({"ui":contribution,"methods":["ui.settings","ui.action.counts"]}))
                .is_ok()
        );
        assert_eq!(
            method(
                &contribution,
                &Interaction::Run {
                    id: "counts".into()
                }
            )
            .unwrap(),
            "ui.action.counts"
        );
        for request in [
            Interaction::View,
            Interaction::Run { id: "draft".into() },
            Interaction::Run {
                id: "foreign.counts".into(),
            },
            Interaction::SaveSetting {
                id: "limit".into(),
                value: Scalar::Integer(11),
                revision: "missing".into(),
            },
            Interaction::SaveSetting {
                id: "token".into(),
                value: Scalar::Bool(false),
                revision: "missing".into(),
            },
        ] {
            assert!(method(&contribution, &request).is_err());
        }
    }
}
