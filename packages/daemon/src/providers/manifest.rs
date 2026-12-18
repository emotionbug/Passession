use psess_protocol::providers::{ProviderMode, get_provider_definition};
use serde_json::{Value, json};
use std::sync::LazyLock;

static DEFINITIONS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(psess_protocol::providers::PROVIDER_DEFINITIONS_JSON)
        .expect("valid shared provider manifest")
});

pub fn builtins() -> &'static [Value] {
    DEFINITIONS["builtins"]
        .as_array()
        .expect("builtin provider definitions")
}

pub fn development() -> &'static [Value] {
    DEFINITIONS["development"]
        .as_array()
        .expect("development provider definitions")
}

/// A model-list override must not bypass the native provider's mode restrictions.
pub struct CatalogModes {
    pub default_id: &'static str,
    modes: &'static [ProviderMode],
    hidden: Option<&'static str>,
}

impl CatalogModes {
    pub(super) fn for_provider(
        family: &str,
        hidden: Option<&'static str>,
        fallback: &'static str,
    ) -> Self {
        let definition = get_provider_definition(family).expect("embedded provider definition");
        let default_id = definition
            .default_mode_id
            .as_deref()
            .filter(|id| Some(*id) != hidden)
            .unwrap_or(fallback);
        Self {
            default_id,
            modes: &definition.modes,
            hidden,
        }
    }

    pub(super) fn available(&self) -> impl Iterator<Item = &'static ProviderMode> {
        self.modes
            .iter()
            .filter(|mode| Some(mode.id.as_str()) != self.hidden)
    }

    // Session replies have never granted unattended authority via display metadata.
    pub(super) fn session_modes(&self) -> Vec<Value> {
        self.available()
            .map(|m| json!({"id":m.id,"label":m.label,"description":m.description}))
            .collect()
    }

    pub(super) fn catalog(&self, models: Vec<Value>) -> Value {
        let mut catalog = json!({"defaultModeId":self.default_id});
        catalog["modes"] = Value::Array(self.session_modes());
        catalog["models"] = Value::Array(models);
        catalog
    }
}

pub fn native_plugin_definitions() -> Vec<Value> {
    [
        ("antigravity","antigravity-provider","Antigravity","Antigravity CLI on your host",false,"agy",include_str!("../../../../plugins/antigravity-provider/icon.svg")),
        ("hoplite","hoplite-provider","Hoplite","Hoplite's coding agent through the local `hoplite acp` bridge",true,"hoplite",include_str!("../../../../plugins/hoplite-provider/icon.svg")),
        ("muse","muse-provider","Muse Code","Plugin provider Muse Code",false,"muse",include_str!("../../../../plugins/muse-provider/icon.svg")),
    ].into_iter().map(|(id,plugin,label,description,required,command,icon)| json!({
        "id":id,"pluginId":plugin,"nativeFamily":id,"label":label,"description":description,
        "requiresConfiguration":required,"command":if id=="hoplite" {vec![command,"acp"]}else{vec![command]},
        "defaultModeId":null,"modes":[],"iconSvg":icon,"supportsExactMcpPreapproval":true
    })).collect()
}
