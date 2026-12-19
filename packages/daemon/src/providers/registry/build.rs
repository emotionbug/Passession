use super::{ProviderEntry, client};
use crate::providers::{
    api::{AgentProvider, ProviderSpec},
    manifest,
    muse::MuseProvider,
};
use crate::state::AppState;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use std::{cell::OnceCell, collections::BTreeMap, sync::Arc};

struct Resolved {
    definition: Value,
    family: String,
    runtime: Value,
    options: Value,
    profile: Vec<Value>,
    additional: Vec<Value>,
    enabled: bool,
    source: &'static str,
    external: Option<String>,
    own_profile_command: bool,
}

fn override_runtime(value: &Value) -> Value {
    let mut runtime = Map::new();
    if let Some(command) = value.get("command") {
        runtime.insert("command".into(), json!({"mode":"replace","argv":command}));
    }
    for key in ["env", "disallowedTools"] {
        if let Some(value) = value.get(key) {
            runtime.insert(key.into(), value.clone());
        }
    }
    Value::Object(runtime)
}
fn merge_runtime(base: &Value, overrides: &Value) -> Value {
    let mut result = Map::new();
    if let Some(command) = overrides.get("command").or_else(|| base.get("command")) {
        result.insert("command".into(), command.clone());
    }
    if base.get("env").is_some() || overrides.get("env").is_some() {
        let mut env = base["env"].as_object().cloned().unwrap_or_default();
        if let Some(values) = overrides["env"].as_object() {
            env.extend(values.clone());
        }
        result.insert("env".into(), Value::Object(env));
    }
    if base.get("disallowedTools").is_some() || overrides.get("disallowedTools").is_some() {
        let values = base["disallowedTools"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(
                overrides["disallowedTools"]
                    .as_array()
                    .into_iter()
                    .flatten(),
            )
            .cloned()
            .collect();
        result.insert("disallowedTools".into(), Value::Array(values));
    }
    Value::Object(result)
}
fn configured_options(value: &Value) -> Option<Value> {
    value.get("options").cloned()
}
fn models(value: &Value, key: &str) -> Vec<Value> {
    value[key].as_array().cloned().unwrap_or_default()
}
fn apply_metadata(mut definition: Value, overrides: &Value) -> Value {
    for key in ["label", "description"] {
        if let Some(value) = overrides.get(key).filter(|value| !value.is_null()) {
            definition[key] = value.clone();
        }
    }
    definition
}
fn registered(
    definition: Value,
    family: String,
    runtime: &Value,
    overrides: &Value,
    source: &'static str,
    external: Option<String>,
) -> Resolved {
    let enabled = overrides["enabled"]
        .as_bool()
        .or_else(|| definition["enabledByDefault"].as_bool())
        .unwrap_or(true);
    let mut definition = apply_metadata(definition, overrides);
    definition["derivedFromProviderId"] = Value::Null;
    definition["enabled"] = json!(enabled);
    Resolved {
        definition,
        family,
        runtime: merge_runtime(runtime, &override_runtime(overrides)),
        options: configured_options(overrides).unwrap_or_else(|| json!({})),
        profile: models(overrides, "models"),
        additional: models(overrides, "additionalModels"),
        enabled,
        source,
        external,
        own_profile_command: source == "custom" && overrides.get("command").is_some(),
    }
}
fn supports_exact(family: &str) -> bool {
    matches!(family, "claude" | "codex" | "opencode")
}
fn has_factory(family: &str) -> bool {
    matches!(
        family,
        "claude"
            | "codex"
            | "copilot"
            | "cursor"
            | "opencode"
            | "pi"
            | "omp"
            | "mock"
            | "mock-slow"
    )
}
fn default_command(
    family: &str,
    definition: &Value,
    env: &BTreeMap<String, String>,
) -> Vec<String> {
    if let Some(command) = definition["command"].as_array() {
        return command
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    match family {
        "pi" | "omp" => vec![crate::providers::pi_omp::default_program(family, env).to_owned()],
        "cursor" => vec!["cursor-agent".into(), "acp".into()],
        "mock" | "mock-slow" => vec![],
        _ => vec![family.to_owned()],
    }
}

pub(super) struct BuiltEntries {
    pub entries: Vec<Arc<ProviderEntry>>,
    pub muse: Vec<Arc<MuseProvider>>,
}

pub(super) fn entries(
    app: &AppState,
    config: &Value,
    previous: &[Arc<ProviderEntry>],
) -> Result<BuiltEntries> {
    let accepted = OnceCell::new();
    let accepts_invalid = |id: &str| {
        // New settings still participate in the caller's configuration transaction.
        // An invalid launch setting already on disk must not prevent startup or rollback.
        let accepted = accepted.get_or_init(|| app.config.snapshot());
        ["providerOverrides", "agentProviderSettings"]
            .iter()
            .all(|key| config[*key][id] == accepted[*key][id])
    };
    let overrides = &config["providerOverrides"];
    let settings = &config["agentProviderSettings"];
    let environment = app.config.environment();
    let development = environment
        .get("PSESS_NODE_ENV")
        .is_some_and(|value| value == "development");
    let mut resolved = Vec::<Resolved>::new();
    for definition in manifest::builtins().iter().chain(if development {
        manifest::development().iter()
    } else {
        [].iter()
    }) {
        let id = definition["id"]
            .as_str()
            .context("Builtin provider id is missing")?;
        let mut definition = definition.clone();
        definition["supportsExactMcpPreapproval"] = json!(supports_exact(id));
        resolved.push(registered(
            definition,
            id.to_owned(),
            &settings[id],
            &overrides[id],
            "builtin",
            None,
        ));
    }
    let native = manifest::native_plugin_definitions();
    let external = app.plugins.registered_providers();
    for (definition, is_external) in native
        .into_iter()
        .map(|value| (value, false))
        .chain(external.into_iter().map(|value| (value, true)))
    {
        let id = definition["id"]
            .as_str()
            .context("Plugin provider id is missing")?
            .to_owned();
        if resolved.iter().any(|entry| entry.definition["id"] == id) {
            bail!("Plugin provider '{id}' conflicts with a built-in provider");
        }
        if let Some(entry) = plugin_definition(definition, is_external, config)? {
            resolved.push(entry);
        }
    }
    if let Some(overrides) = overrides.as_object() {
        for (id, override_value) in overrides {
            if resolved.iter().any(|entry| entry.definition["id"] == *id)
                || manifest::builtins()
                    .iter()
                    .any(|definition| definition["id"] == *id)
            {
                continue;
            }
            let Some(base_id) = override_value["extends"]
                .as_str()
                .filter(|extends| !extends.is_empty())
            else {
                continue;
            };
            match derived(id, base_id, override_value, &resolved) {
                Ok(entry) => resolved.push(entry),
                Err(error) => skip_invalid_config(&accepts_invalid, id, error)?,
            }
        }
    }
    instantiate(app, resolved, previous, &environment, &accepts_invalid)
}

fn derived(id: &str, base_id: &str, overrides: &Value, resolved: &[Resolved]) -> Result<Resolved> {
    let label = || {
        overrides["label"]
            .as_str()
            .filter(|label| !label.is_empty())
            .ok_or_else(|| anyhow!("Custom provider '{id}' requires a label"))
    };
    let mut entry = if base_id == "acp" {
        if overrides["command"]
            .as_array()
            .is_none_or(|command| command.is_empty())
        {
            bail!("ACP provider '{id}' requires a command");
        }
        let family = if matches!(id, "cursor" | "kimi" | "kiro" | "traecli") {
            id
        } else {
            "acp"
        };
        registered(
            json!({"id":id,"label":label()?,"description":"Custom ACP provider","defaultModeId":null,"modes":[],"supportsExactMcpPreapproval":id=="hub-e2e"}),
            family.to_owned(),
            &Value::Null,
            overrides,
            "custom",
            None,
        )
    } else {
        let base = resolved
            .iter()
            .find(|entry| entry.definition["id"] == base_id)
            .ok_or_else(|| {
                anyhow!("Custom provider '{id}' extends unknown provider '{base_id}'")
            })?;
        if !has_factory(base_id) {
            bail!("No provider client factory registered for '{base_id}'");
        }
        let mut definition = base.definition.clone();
        definition["id"] = json!(id);
        definition["label"] = json!(label()?);
        let mut entry = registered(
            definition,
            base_id.to_owned(),
            &base.runtime,
            overrides,
            "custom",
            None,
        );
        entry.options = configured_options(overrides).unwrap_or_else(|| base.options.clone());
        entry.definition["derivedFromProviderId"] = json!(base_id);
        entry
    };
    entry.enabled = overrides["enabled"] != false;
    entry.definition["enabled"] = json!(entry.enabled);
    Ok(entry)
}

fn skip_invalid_config(
    accepts_invalid: &impl Fn(&str) -> bool,
    id: &str,
    error: anyhow::Error,
) -> Result<()> {
    if !accepts_invalid(id) {
        let message = format!("Invalid configuration for provider '{id}': {error}");
        return Err(error.context(message));
    }
    tracing::warn!(provider = id, %error, "Skipping provider with invalid configuration");
    Ok(())
}

// Startup already owns the built-in/native/derived registry. Resolve and create
// only newly published external contributions, retaining every existing entry.
pub(super) fn plugin_entries(
    app: &AppState,
    config: &Value,
    mut previous: Vec<Arc<ProviderEntry>>,
    definitions: Vec<Value>,
) -> Result<BuiltEntries> {
    let mut resolved = Vec::new();
    for definition in definitions {
        if let Some(entry) = plugin_definition(definition, true, config)? {
            let id = &entry.definition["id"];
            if previous
                .iter()
                .any(|old| old.definition["id"] == *id && old.identity["external"].is_null())
            {
                bail!("Plugin provider '{id}' conflicts with an existing provider");
            }
            resolved.push(entry);
        }
    }
    let mut built = instantiate(app, resolved, &previous, &app.config.environment(), &|_| {
        true
    })?;
    // A worker failure may have already refreshed external contributions while
    // startup was publishing them. Reuse those entries, without duplicating them.
    previous.retain(|entry| entry.identity["external"].is_null());
    // Full configuration builds place external contributions before derived
    // overrides; retain that same catalog ordering without rebuilding them.
    let insertion = previous
        .iter()
        .position(|entry| {
            entry.source == "custom"
                && config["providerOverrides"][&entry.spec.id]["extends"]
                    .as_str()
                    .is_some_and(|base| !base.is_empty())
        })
        .unwrap_or(previous.len());
    let mut entries = previous;
    entries.splice(insertion..insertion, built.entries);
    built.entries = entries;
    Ok(built)
}

fn plugin_definition(
    definition: Value,
    external: bool,
    config: &Value,
) -> Result<Option<Resolved>> {
    let id = definition["id"]
        .as_str()
        .context("Plugin provider id is missing")?
        .to_owned();
    let overrides = &config["providerOverrides"];
    let configured = overrides.get(&id);
    if (definition["requiresConfiguration"] == true && configured.is_none())
        || configured
            .and_then(|value| value["extends"].as_str())
            .is_some_and(|base| !base.is_empty())
    {
        return Ok(None);
    }
    let family = if external {
        id.clone()
    } else {
        definition["nativeFamily"]
            .as_str()
            .context("Native plugin family is missing")?
            .to_owned()
    };
    Ok(Some(registered(
        definition,
        family,
        &config["agentProviderSettings"][&id],
        &overrides[&id],
        "custom",
        external.then_some(id),
    )))
}

fn launch_settings(
    resolved: &Resolved,
    environment: &BTreeMap<String, String>,
) -> Result<(Vec<String>, BTreeMap<String, String>)> {
    let command = if resolved.runtime["command"]["mode"] == "replace" {
        resolved.runtime["command"]["argv"]
            .as_array()
            .context("Provider command argv must be an array")?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .context("Provider command arguments must be strings")
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        default_command(&resolved.family, &resolved.definition, environment)
    };
    let env = resolved.runtime["env"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| {
            Ok((
                key.clone(),
                value
                    .as_str()
                    .context("Provider environment values must be strings")?
                    .to_owned(),
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    if resolved.family == "omp" {
        crate::providers::pi_omp::validate_catalog_options(&resolved.options)?;
    }
    Ok((command, env))
}

fn instantiate(
    app: &AppState,
    resolved: Vec<Resolved>,
    previous: &[Arc<ProviderEntry>],
    environment: &BTreeMap<String, String>,
    accepts_invalid: &impl Fn(&str) -> bool,
) -> Result<BuiltEntries> {
    let mut entries = Vec::with_capacity(resolved.len());
    let mut muse = Vec::new();
    for resolved in resolved {
        let id = resolved.definition["id"]
            .as_str()
            .context("Provider id is missing")?
            .to_owned();
        let (command, env) = match launch_settings(&resolved, environment) {
            Ok(settings) => settings,
            Err(error) => {
                skip_invalid_config(accepts_invalid, &id, error)?;
                continue;
            }
        };
        let update_supported = super::super::update::supported(
            &resolved.family,
            resolved.enabled,
            resolved.own_profile_command,
            &resolved.options,
        );
        let identity = json!({"definition":resolved.definition,"family":resolved.family,"runtime":resolved.runtime,"options":resolved.options,"profile":resolved.profile,"additional":resolved.additional,"command":command,"external":resolved.external,"updateSupported":update_supported});
        if let Some(old) = previous
            .iter()
            .find(|entry| entry.spec.id == id && entry.identity == identity)
        {
            entries.push(old.clone());
            continue;
        }
        let spec = ProviderSpec {
            id: id.clone(),
            family: resolved.family,
            command,
            env,
            options: resolved.options.clone(),
            defaults: json!({}),
            runtime_settings: resolved.runtime,
            configured_models: resolved
                .profile
                .iter()
                .chain(&resolved.additional)
                .cloned()
                .collect(),
        };
        let raw: Arc<dyn AgentProvider> = if let Some(external) = resolved.external {
            match app.plugins.create_provider(&external, spec.clone()) {
                Ok(provider) => provider,
                Err(error) => {
                    tracing::warn!(provider = %external, %error, "Plugin provider disappeared during registration");
                    continue;
                }
            }
        } else {
            match spec.family.as_str() {
                "claude" => Arc::new(crate::providers::claude::ClaudeProvider::new(spec.clone())),
                "codex" => Arc::new(crate::providers::codex::CodexProvider::new(spec.clone())),
                "opencode" => Arc::new(crate::providers::opencode::OpenCodeProvider::new(
                    spec.clone(),
                )),
                "pi" | "omp" => {
                    Arc::new(crate::providers::pi_omp::JsonlProvider::new(spec.clone()))
                }
                "copilot" | "cursor" | "kimi" | "kiro" | "traecli" | "acp" => {
                    Arc::new(crate::providers::acp::AcpProvider::new(spec.clone()))
                }
                "antigravity" => Arc::new(crate::providers::antigravity::AntigravityProvider::new(
                    spec.clone(),
                )),
                "hoplite" => Arc::new(crate::providers::hoplite::HopliteProvider::new(
                    spec.clone(),
                )),
                "muse" => {
                    let provider = Arc::new(MuseProvider::new(spec.clone()));
                    muse.push(provider.clone());
                    provider
                }
                "mock" | "mock-slow" => Arc::new(
                    crate::providers::development::DevelopmentProvider::new(&spec.family)?,
                ),
                family => bail!("No provider client factory registered for '{family}'"),
            }
        };
        let wrapped = client::wrap_client(
            raw,
            id,
            resolved.profile.clone(),
            resolved.additional.clone(),
            false,
            resolved.options,
        )?;
        entries.push(Arc::new(ProviderEntry {
            definition: Arc::new(resolved.definition),
            spec,
            client: wrapped,
            enabled: resolved.enabled,
            source: resolved.source,
            update_supported,
            profile_models: resolved.profile,
            additional_models: resolved.additional,
            profile_models_are_additive: false,
            identity,
        }));
    }
    Ok(BuiltEntries { entries, muse })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pi_and_omp_commands_respect_overrides_without_crossing_families() {
        let mut env = BTreeMap::from([("PI_ACP_PI_COMMAND".into(), "legacy-pi".into())]);
        assert_eq!(default_command("pi", &Value::Null, &env), ["legacy-pi"]);
        assert_eq!(default_command("omp", &Value::Null, &env), ["omp"]);
        env.insert("PI_COMMAND".into(), "modern-pi".into());
        env.insert("OMP_COMMAND".into(), "custom-omp".into());
        assert_eq!(default_command("pi", &Value::Null, &env), ["modern-pi"]);
        assert_eq!(default_command("omp", &Value::Null, &env), ["custom-omp"]);
        let definition = json!({"command":["wrapper","--profile=test"]});
        assert_eq!(
            default_command("omp", &definition, &env),
            ["wrapper", "--profile=test"]
        );
    }

    #[tokio::test]
    async fn invalid_saved_provider_options_do_not_block_other_providers() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let home = temporary.path().join("daemon");
        let app = AppState::new(
            home.clone(),
            temporary.path().join("user"),
            temporary.path().join("bin/psess"),
        );
        tokio::fs::create_dir_all(&home).await?;
        tokio::fs::write(
            home.join("config.json"),
            br#"{"agents":{"providers":{
                "broken-omp":{"extends":"omp","label":"Broken","options":{"catalogDiscovery":false}},
                "working-omp":{"extends":"omp","label":"Working"}
            }}}"#,
        )
        .await?;
        app.config.initialize_with_overrides(&json!({})).await?;
        app.providers.initialize().await?;
        assert!(app.providers.get("broken-omp").is_err());
        assert!(app.providers.get("working-omp").is_ok());
        assert!(app.providers.get("claude").is_ok());

        let saved = app.config.snapshot();
        let mut invalid = saved.clone();
        invalid["providerOverrides"]["working-omp"]["options"] = json!({"toolUpdate":true});
        assert!(app.providers.apply_config(&invalid, &saved).await.is_err());
        assert!(app.providers.get("working-omp").is_ok());
        app.providers.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn vanished_plugin_registration_does_not_block_healthy_providers() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let app = AppState::new(
            temporary.path().join("daemon"),
            temporary.path().join("user"),
            temporary.path().join("bin/psess"),
        );
        app.config.initialize_with_overrides(&json!({})).await?;
        let config = app.config.snapshot();
        let initial = entries(&app, &config, &[])?;
        let merged = plugin_entries(
            &app,
            &config,
            initial.entries,
            vec![json!({"id":"vanished","label":"Vanished"})],
        )?;
        assert!(merged.entries.iter().any(|entry| entry.spec.id == "claude"));
        assert!(
            !merged
                .entries
                .iter()
                .any(|entry| entry.spec.id == "vanished")
        );
        Ok(())
    }

    #[tokio::test]
    async fn startup_plugin_merge_reuses_the_existing_registry() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let app = AppState::new(
            temporary.path().join("daemon"),
            temporary.path().join("user"),
            temporary.path().join("bin/psess"),
        );
        app.config.initialize_with_overrides(&json!({})).await?;
        let config = app.config.snapshot();
        let initial = entries(&app, &config, &[])?;
        let previous = initial.entries.clone();
        // Invalid built-in command data would fail a second full resolution;
        // the startup merge must not inspect or recreate the early registry.
        let mut next = config;
        next["providerOverrides"]["claude"] = json!({"command":[1]});
        let merged = plugin_entries(&app, &next, initial.entries, Vec::new())?;
        assert_eq!(merged.entries.len(), previous.len());
        assert!(
            merged
                .entries
                .iter()
                .zip(&previous)
                .all(|(new, old)| Arc::ptr_eq(new, old))
        );
        assert!(merged.muse.is_empty());
        Ok(())
    }
}
