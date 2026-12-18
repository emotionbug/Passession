//! Port of `lib/features/chat/composer/agent_form.dart` (create-agent form resolution and the
//! remembered `createAgentPreferences`). Pure functions over provider snapshot JSON.

use super::json::*;
use serde_json::{Map, Value, json};

/// create-agent-preferences: the remembered new-agent selection, stored in the app
/// preferences under this key.
pub const FORM_PREFERENCES_KEY: &str = "createAgentPreferences";

/// preferences.ts parseFormPreferences.
pub fn parse_form_preferences(value: &Value) -> Value {
    let Some(source) = value.as_object() else {
        return json!({});
    };
    let mut providers = Map::new();
    if let Some(entries) = get(value, "providerPreferences").as_object() {
        for (provider, prefs) in entries {
            let mut next = Map::new();
            if let Some(model) = prefs.get("model").and_then(Value::as_str) {
                next.insert("model".into(), Value::String(model.into()));
            }
            if let Some(mode) = prefs.get("mode").and_then(Value::as_str) {
                next.insert("mode".into(), Value::String(mode.into()));
            }
            let mut thinking = Map::new();
            if let Some(rows) = prefs.get("thinkingByModel").and_then(Value::as_object) {
                for (model, option) in rows {
                    if option.is_string() {
                        thinking.insert(model.clone(), option.clone());
                    }
                }
            }
            if !thinking.is_empty() {
                next.insert("thinkingByModel".into(), Value::Object(thinking));
            }
            if let Some(features) = prefs.get("featureValues").filter(|v| v.is_object()) {
                next.insert("featureValues".into(), features.clone());
            }
            providers.insert(provider.clone(), Value::Object(next));
        }
    }
    let mut out = Map::new();
    if let Some(provider) = source.get("provider").filter(|v| v.is_string()) {
        out.insert("provider".into(), provider.clone());
    }
    if !providers.is_empty() {
        out.insert("providerPreferences".into(), Value::Object(providers));
    }
    for key in ["favoriteModels", "isolation", "launchTarget"] {
        if let Some(field) = source.get(key).filter(|v| !v.is_null()) {
            out.insert(key.into(), field.clone());
        }
    }
    Value::Object(out)
}

#[derive(Default)]
pub struct ProviderPrefsUpdate<'a> {
    pub model: Option<&'a str>,
    pub mode: Option<&'a str>,
    pub clear_mode: bool,
    pub thinking_by_model: Option<Map<String, Value>>,
    pub feature_values: Option<Map<String, Value>>,
}

/// preferences.ts mergeProviderPreferences.
pub fn merge_provider_preferences(
    preferences: &Value,
    provider: &str,
    update: ProviderPrefsUpdate,
) -> Value {
    let mut all = obj(get(preferences, "providerPreferences"));
    let mut next = obj(all.get(provider).unwrap_or(&Value::Null));
    if let Some(model) = update.model {
        next.insert("model".into(), Value::String(model.into()));
    }
    if update.clear_mode {
        next.remove("mode");
    } else if let Some(mode) = update.mode {
        next.insert("mode".into(), Value::String(mode.into()));
    }
    if let Some(thinking) = update.thinking_by_model {
        let mut merged_thinking = obj(next.get("thinkingByModel").unwrap_or(&Value::Null));
        merged_thinking.extend(thinking);
        next.insert("thinkingByModel".into(), Value::Object(merged_thinking));
    }
    if let Some(features) = update.feature_values {
        let mut merged_features = obj(next.get("featureValues").unwrap_or(&Value::Null));
        merged_features.extend(features);
        next.insert("featureValues".into(), Value::Object(merged_features));
    }
    all.insert(provider.into(), Value::Object(next));
    let mut out = obj(preferences);
    out.insert("provider".into(), Value::String(provider.into()));
    out.insert("providerPreferences".into(), Value::Object(all));
    Value::Object(out)
}

fn entry<'a>(providers: &'a [Value], provider: &str) -> Option<&'a Value> {
    providers
        .iter()
        .find(|entry| get(entry, "provider").as_str() == Some(provider))
}

/// A missing directory means the host default, not the filesystem root.
pub(in crate::features) fn provider_scope(cwd: &str) -> &str {
    let cwd = cwd.trim();
    match cwd.trim_end_matches('/') {
        "" if !cwd.is_empty() => "/",
        path => path,
    }
}

/// The provider entry for `provider` in the snapshot.
pub fn provider_entry<'a>(providers: &'a [Value], provider: &str) -> Option<&'a Value> {
    entry(providers, provider)
}

/// Keep the catalog borrowed throughout form resolution. Selection and alias
/// matching must both exclude unavailable rows, even when choosing the default.
fn ready_models<'a>(providers: &'a [Value], provider: &str) -> Option<&'a [Value]> {
    let entry = entry(providers, provider)?;
    (entry["status"] == "ready").then(|| list_ref(&entry["models"]))
}

fn selectable_rows(models: &[Value]) -> impl Iterator<Item = &Value> + Clone {
    models
        .iter()
        .filter(|model| model.is_object() && model["isSelectable"] != false)
}

pub(crate) fn selectable(entry: &Value) -> impl Iterator<Item = &Value> + Clone {
    selectable_rows(list_ref(&entry["models"]))
}

pub fn selectable_models(entry: &Value) -> Vec<Value> {
    selectable(entry).cloned().collect()
}

/// Empty means the provider's default. An explicit unknown ID must not display
/// another model's settings, even if that model happens to be the default.
pub(crate) fn selected_model<'a>(entry: &'a Value, id: &str) -> Option<&'a Value> {
    let id = id.trim();
    let models = list_ref(&entry["models"]);
    if id.is_empty() {
        return default_model(models);
    }
    find_model_by_reference(Some(models), id)
}

/// model-catalog.ts findModelByReference: by id, then by alias.
pub fn find_model_by_reference<'a>(
    models: Option<&'a [Value]>,
    model_id: &str,
) -> Option<&'a Value> {
    let id = model_id.trim();
    let models = models?;
    if models.is_empty() || id.is_empty() {
        return None;
    }
    let mut selectable = selectable_rows(models);
    selectable
        .clone()
        .find(|m| m["id"] == id)
        .or_else(|| selectable.find(|m| list_ref(&m["aliases"]).iter().any(|a| a == id)))
}

fn default_model(models: &[Value]) -> Option<&Value> {
    let mut selectable = selectable_rows(models);
    selectable
        .clone()
        .find(|m| m["isDefault"] == true)
        .or_else(|| selectable.next())
}

enum MissingModel {
    KeepRequested,
    ProviderDefault,
}

struct ModelChoice<'a> {
    id: &'a str,
    row: Option<&'a Value>,
}

fn model_choice<'a>(
    models: Option<&'a [Value]>,
    requested: &'a str,
    missing: MissingModel,
) -> ModelChoice<'a> {
    let requested = requested.trim();
    let Some(models) = models else {
        return ModelChoice {
            id: requested,
            row: None,
        };
    };
    let row = find_model_by_reference(Some(models), requested);
    let mut id = row.map_or("", |model| s(&model["id"]));
    if id.is_empty() {
        id = match missing {
            MissingModel::KeepRequested if requested != "default" => requested,
            MissingModel::KeepRequested => default_model(models).map_or(requested, |m| s(&m["id"])),
            MissingModel::ProviderDefault => default_model(models).map_or("", |m| s(&m["id"])),
        };
    }
    // Aliases and defaults can point at a later duplicate. Thinking always belongs
    // to the first selectable row for the canonical ID.
    let row = if id == requested {
        row
    } else {
        find_model_by_reference(Some(models), id)
    };
    ModelChoice { id, row }
}

pub(crate) fn selected_thinking<'a>(
    options: &'a [Value],
    requested: &str,
    default: &str,
) -> Option<&'a Value> {
    options
        .iter()
        .find(|o| o["id"] == requested)
        .or_else(|| options.iter().find(|o| o["id"] == default))
        .or_else(|| options.iter().find(|o| o["isDefault"] == true))
        .or_else(|| options.first())
}

fn model_thinking<'a>(model: &'a Value, requested: &'a str) -> &'a str {
    let default = s(&model["defaultThinkingOptionId"]);
    let Some(options) = model["thinkingOptions"].as_array() else {
        return if requested.is_empty() {
            default
        } else {
            requested
        };
    };
    selected_thinking(options, requested, default)
        .map(|o| s(&o["id"]))
        .unwrap_or_default()
}

/// resolve-agent-form.ts resolveThinkingOptionId.
pub fn resolve_thinking_option_id(
    models: Option<&[Value]>,
    model_id: &str,
    requested: &str,
) -> String {
    find_model_by_reference(models, model_id)
        .map(|model| model_thinking(model, requested.trim()).to_owned())
        .unwrap_or_default()
}

fn preferred_thinking<'a>(choice: &ModelChoice, provider_prefs: &'a Value) -> &'a str {
    let by_model = get(provider_prefs, "thinkingByModel");
    if !non_empty_obj(by_model) {
        return "";
    }
    let id = choice.row.map_or(choice.id, |m| s(&m["id"]));
    let aliases = choice.row.map_or(&[][..], |m| list_ref(&m["aliases"]));
    std::iter::once(id)
        .chain(aliases.iter().filter_map(Value::as_str))
        .map(|reference| s(get(by_model, reference)).trim())
        .find(|id| !id.is_empty())
        .unwrap_or_default()
}

/// resolve-agent-form.ts resolvePreferredModeId.
pub(crate) fn selected_mode<'a>(
    modes: &'a [Value],
    requested: &str,
    default: &str,
) -> Option<&'a Value> {
    modes
        .iter()
        .find(|m| m["id"] == requested)
        .or_else(|| modes.iter().find(|m| m["id"] == default))
        .or_else(|| modes.iter().find(|m| m["isUnattended"] != true))
}

fn preferred_mode_id(
    providers: &[Value],
    provider: &str,
    initial: &str,
    preferred: &str,
) -> String {
    let requested = if initial.trim().is_empty() {
        preferred.trim()
    } else {
        initial.trim()
    };
    let Some(entry) = entry(providers, provider) else {
        return requested.to_owned();
    };
    let status = s(&entry["status"]);
    if entry["enabled"] == false
        || !matches!(status, "ready" | "loading")
        || (status == "loading" && !requested.is_empty())
    {
        return requested.to_owned();
    }
    let modes = list_ref(&entry["modes"]);
    let default = s(&entry["defaultModeId"]);
    if modes.is_empty() {
        return default.to_owned();
    }
    selected_mode(modes, requested, default)
        .map(|mode| owned(&mode["id"]))
        .unwrap_or_default()
}

fn config(
    provider: Option<&str>,
    model: &str,
    mode_id: &str,
    thinking: &str,
    features: &Value,
) -> Value {
    let mut out = Map::new();
    if let Some(provider) = provider.filter(|p| !p.is_empty()) {
        out.insert("provider".into(), Value::String(provider.into()));
    }
    if !model.is_empty() {
        out.insert("model".into(), Value::String(model.into()));
    }
    if !mode_id.is_empty() {
        out.insert("modeId".into(), Value::String(mode_id.into()));
    }
    if !thinking.is_empty() {
        out.insert("thinkingOptionId".into(), Value::String(thinking.into()));
    }
    if non_empty_obj(features) {
        out.insert("featureValues".into(), features.clone());
    }
    Value::Object(out)
}

fn provider_prefs<'a>(preferences: &'a Value, provider: &str) -> &'a Value {
    get(get(preferences, "providerPreferences"), provider)
}

/// resolve-agent-form.ts resolveFormStateFromProviderModels with nothing user-modified.
pub fn resolve_initial_agent_config(
    initial: &Value,
    preferences: &Value,
    providers: &[Value],
) -> Value {
    let mut provider = s_or(get(initial, "provider"), s(get(preferences, "provider")));
    // Suggest OMP only for a fresh, unconfigured draft. Never reinterpret a
    // model belonging to another host or silently submit to another provider.
    if provider.is_empty() {
        let available = entry(providers, "omp").is_some_and(|omp| {
            omp["enabled"] != false
                && omp["status"] == "ready"
                && list_ref(&omp["models"])
                    .iter()
                    .any(|m| m["isSelectable"] != false && !s(&m["id"]).is_empty())
        });
        if !available || !s(get(initial, "model")).is_empty() {
            return config(None, "", "", "", &Value::Null);
        }
        provider = "omp";
    }
    let prefs = provider_prefs(preferences, provider);
    let models_ref = ready_models(providers, provider);
    let mode_id = preferred_mode_id(
        providers,
        provider,
        s(get(initial, "modeId")),
        s(get(prefs, "mode")),
    );
    let initial_model = s(get(initial, "model")).trim();
    let requested = if initial_model.is_empty() {
        s(get(prefs, "model"))
    } else {
        initial_model
    };
    let model = model_choice(models_ref, requested, MissingModel::KeepRequested);
    let initial_thinking = s(get(initial, "thinkingOptionId")).trim();
    let mut thinking = if initial_thinking.is_empty() {
        preferred_thinking(&model, prefs)
    } else {
        initial_thinking
    };
    if models_ref.is_some() {
        thinking = model.row.map_or("", |row| model_thinking(row, thinking));
    }
    config(
        Some(provider),
        model.id,
        &mode_id,
        thinking,
        get(initial, "featureValues"),
    )
}

#[test]
fn fresh_draft_prefers_usable_omp_and_never_replaces_a_saved_or_explicit_provider() {
    let mut catalog = [
        json!({"provider":"codex","status":"ready","models":[{"id":"other"}]}),
        json!({"provider":"omp","status":"ready","models":[{"id":"hidden","isSelectable":false},{"id":"omp-default","isDefault":true}]}),
    ];
    let empty = Value::Null;
    let fresh = resolve_initial_agent_config(&empty, &empty, &catalog);
    assert_eq!(fresh["provider"], "omp");
    assert_eq!(
        effective_submit_config(&fresh, &catalog)["model"],
        "omp-default"
    );
    let saved = json!({"provider":"codex"});
    assert_eq!(
        resolve_initial_agent_config(&empty, &saved, &catalog)["provider"],
        "codex"
    );
    assert_eq!(
        resolve_initial_agent_config(&json!({"provider":"claude"}), &saved, &catalog)["provider"],
        "claude"
    );
    catalog[1]["enabled"] = json!(false);
    assert!(resolve_initial_agent_config(&empty, &empty, &catalog)["provider"].is_null());
    catalog[1]["enabled"] = json!(true);
    catalog[1]["models"][1]["isSelectable"] = json!(false);
    assert!(resolve_initial_agent_config(&empty, &empty, &catalog)["provider"].is_null());
}

/// resolve-agent-form.ts SET_PROVIDER_AND_MODEL_FROM_USER / SET_MODEL_FROM_USER.
pub fn apply_user_model_choice(
    previous: &Value,
    provider: &str,
    model_id: &str,
    preferences: &Value,
    providers: &[Value],
) -> Value {
    let models_ref = ready_models(providers, provider);
    let prefs = provider_prefs(preferences, provider);
    let model = model_choice(models_ref, model_id, MissingModel::ProviderDefault);
    let same_provider = get(previous, "provider").as_str() == Some(provider);
    let previous_model = s(get(previous, "model")).trim();
    let same_model = same_provider
        && (previous_model == model.id
            || models_ref.is_some_and(|models| {
                find_model_by_reference(Some(models), previous_model)
                    .map_or("", |row| s(&row["id"]))
                    == model.id
            }));
    let requested_thinking = if same_model {
        s(get(previous, "thinkingOptionId")).trim()
    } else {
        preferred_thinking(&model, prefs)
    };
    let mode = preferred_mode_id(
        providers,
        provider,
        if same_provider {
            s(&previous["modeId"])
        } else {
            ""
        },
        s(&prefs["mode"]),
    );
    let features = if same_provider {
        get(previous, "featureValues")
    } else {
        &Value::Null
    };
    config(
        Some(provider),
        model.id,
        &mode,
        model
            .row
            .map_or("", |row| model_thinking(row, requested_thinking)),
        features,
    )
}

/// resolve-agent-form.ts applyProfile.
pub fn apply_profile_choice(profile: &Value, preferences: &Value, providers: &[Value]) -> Value {
    let provider = s(get(profile, "provider"));
    let models_ref = ready_models(providers, provider);
    let prefs = provider_prefs(preferences, provider);
    let preferred_model = s_or(get(profile, "model"), s(get(prefs, "model")));
    let model = model_choice(models_ref, preferred_model, MissingModel::ProviderDefault);
    let mode_id = preferred_mode_id(
        providers,
        provider,
        s(&profile["modeId"]),
        s(&prefs["mode"]),
    );
    let profile_thinking = s(&profile["thinkingOptionId"]).trim();
    let thinking = model.row.map_or(profile_thinking, |row| {
        let requested = if profile_thinking.is_empty() {
            preferred_thinking(&model, prefs)
        } else {
            profile_thinking
        };
        model_thinking(row, requested)
    });
    config(
        Some(provider),
        model.id,
        &mode_id,
        thinking,
        get(profile, "featureValues"),
    )
}

fn single(model: &str, thinking: &str) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(model.into(), Value::String(thinking.into()));
    map
}

fn opt(text: &str) -> Option<&str> {
    if text.is_empty() { None } else { Some(text) }
}

/// The preferences after the user changed `previous` to `next`.
pub fn remember_user_selection(preferences: &Value, previous: &Value, next: &Value) -> Value {
    let provider = s(get(next, "provider"));
    if provider.is_empty() {
        return preferences.clone();
    }
    let model = s(get(next, "model"));
    if get(previous, "provider") != get(next, "provider")
        || get(previous, "model") != get(next, "model")
    {
        return merge_provider_preferences(
            preferences,
            provider,
            ProviderPrefsUpdate {
                model: opt(model),
                ..Default::default()
            },
        );
    }
    if get(previous, "modeId") != get(next, "modeId") {
        return merge_provider_preferences(
            preferences,
            provider,
            ProviderPrefsUpdate {
                mode: opt(s(get(next, "modeId"))),
                ..Default::default()
            },
        );
    }
    if get(previous, "thinkingOptionId") != get(next, "thinkingOptionId") && !model.is_empty() {
        return merge_provider_preferences(
            preferences,
            provider,
            ProviderPrefsUpdate {
                thinking_by_model: Some(single(model, s(get(next, "thinkingOptionId")))),
                ..Default::default()
            },
        );
    }
    let before = obj(get(previous, "featureValues"));
    let mut changed = Map::new();
    if let Some(after) = get(next, "featureValues").as_object() {
        for (key, value) in after {
            if before.get(key) != Some(value) {
                changed.insert(key.clone(), value.clone());
            }
        }
    }
    if !changed.is_empty() {
        return merge_provider_preferences(
            preferences,
            provider,
            ProviderPrefsUpdate {
                feature_values: Some(changed),
                ..Default::default()
            },
        );
    }
    preferences.clone()
}

/// The feature values remembered for `provider`.
pub fn remembered_feature_values(preferences: &Value, provider: &str) -> Value {
    Value::Object(obj(get(
        provider_prefs(preferences, provider),
        "featureValues",
    )))
}

fn offered_value<'a>(feature: &Value, value: &'a Value) -> Option<&'a Value> {
    let valid = match s(&feature["type"]) {
        "toggle" => value.is_boolean(),
        "select" => {
            value.is_string()
                && list_ref(&feature["options"])
                    .iter()
                    .any(|o| o["id"] == *value)
        }
        _ => !value.is_null(),
    };
    valid.then_some(value)
}

pub(crate) fn feature_value<'a>(config: &'a Value, feature: &'a Value) -> &'a Value {
    let id = s(&feature["id"]);
    offered_value(feature, &config["featureValues"][id]).unwrap_or(&feature["value"])
}

/// feature-preferences.ts resolveFeatureValues.
pub fn resolve_feature_values(features: &[Value], remembered: &Value, local: &Value) -> Value {
    let mut out = Map::new();
    for feature in features {
        let id = s(get(feature, "id"));
        if let Some(value) = local
            .get(id)
            .or_else(|| remembered.get(id))
            .and_then(|value| offered_value(feature, value))
        {
            out.insert(id.into(), value.clone());
        }
    }
    Value::Object(out)
}

/// feature-preferences.ts applyFeatureValues.
pub fn apply_feature_values(features: &[Value], values: &Value) -> Vec<Value> {
    features
        .iter()
        .map(|feature| match values.get(s(get(feature, "id"))) {
            Some(value) => {
                let mut next = feature.clone();
                set(&mut next, "value", value.clone());
                next
            }
            None => feature.clone(),
        })
        .collect()
}

/// preferences.ts applyAgentProfilePreferences.
pub fn remember_profile_selection(
    preferences: &Value,
    previous_provider: &str,
    providers: &[Value],
    config: &Value,
    profile_feature_values: &Value,
) -> Value {
    let mut result = preferences.clone();
    if !previous_provider.is_empty() {
        let previous_mode = owned(get(provider_prefs(&result, previous_provider), "mode"));
        let offered: Vec<String> = entry(providers, previous_provider)
            .map(|e| {
                maps(get(e, "modes"))
                    .iter()
                    .map(|m| owned(get(m, "id")))
                    .collect()
            })
            .unwrap_or_default();
        if !previous_mode.is_empty() && !offered.contains(&previous_mode) {
            result = merge_provider_preferences(
                &result,
                previous_provider,
                ProviderPrefsUpdate {
                    clear_mode: true,
                    ..Default::default()
                },
            );
        }
    }
    let model = s(get(config, "model"));
    let mode = s(get(config, "modeId"));
    let thinking = s(get(config, "thinkingOptionId"));
    merge_provider_preferences(
        &result,
        s(get(config, "provider")),
        ProviderPrefsUpdate {
            model: opt(model),
            mode: opt(mode),
            clear_mode: mode.is_empty(),
            thinking_by_model: (!model.is_empty() && !thinking.is_empty())
                .then(|| single(model, thinking)),
            feature_values: Some(obj(profile_feature_values)),
        },
    )
}

/// use-agent-form-state.ts persistProviderPreferences, on submit.
pub fn remember_submitted_selection(
    preferences: &Value,
    config: &Value,
    providers: &[Value],
) -> Value {
    let provider = s(get(config, "provider"));
    if provider.is_empty() {
        return preferences.clone();
    }
    let models = ready_models(providers, provider);
    let typed = s(get(config, "model"));
    let resolved = if typed.trim().is_empty() {
        None
    } else {
        find_model_by_reference(models, typed)
    };
    let model = resolved
        .map(|m| s_or(get(m, "id"), typed).to_owned())
        .unwrap_or_else(|| typed.to_owned());
    let mode = s(get(config, "modeId"));
    let thinking = s(get(config, "thinkingOptionId"));
    merge_provider_preferences(
        preferences,
        provider,
        ProviderPrefsUpdate {
            model: opt(&model),
            mode: opt(mode),
            thinking_by_model: (!model.is_empty() && !thinking.is_empty())
                .then(|| single(&model, thinking)),
            ..Default::default()
        },
    )
}

/// provider-selection.ts resolveEffectiveComposer*: the config a draft submits.
pub fn effective_submit_config(config: &Value, providers: &[Value]) -> Value {
    let provider = s(&config["provider"]);
    let requested = s(&config["model"]).trim();
    let entry = entry(providers, provider);
    let selected = entry.and_then(|e| selected_model(e, requested));
    let model = if requested.is_empty() {
        selected.map(|m| s(&m["id"])).unwrap_or_default()
    } else {
        requested
    };
    let mode_id = preferred_mode_id(providers, provider, s(&config["modeId"]), "");
    let thinking = s(&config["thinkingOptionId"]).trim();
    let thinking = if entry.is_some_and(|e| e["status"] == "ready") {
        selected.map_or(thinking, |m| model_thinking(m, thinking))
    } else {
        thinking
    };
    let mut out = obj(config);
    out.remove("model");
    out.remove("modeId");
    out.remove("thinkingOptionId");
    if !model.is_empty() {
        out.insert("model".into(), Value::from(model));
    }
    if !mode_id.is_empty() {
        out.insert("modeId".into(), Value::String(mode_id));
    }
    if !thinking.is_empty() {
        out.insert("thinkingOptionId".into(), Value::from(thinking));
    }
    Value::Object(out)
}

#[test]
fn unavailable_defaults_and_aliases_never_replace_a_selectable_model() {
    let providers = provider_entries(&json!({"compactSnapshot": {
        "thinkingSets":[{"options":[{"id":"low"},{"id":"high"}]}],
        "entries":[{"provider":"custom","status":"ready","models":[
            {"id":"hidden","aliases":["shortcut"],"isSelectable":false,"isDefault":true},
            {"id":"available","aliases":["shortcut"],"thinkingSet":0}
        ]}]
    }}));
    let prefs = json!({"provider":"custom","providerPreferences":{"custom":{
        "model":"shortcut","thinkingByModel":{"shortcut":"high"}
    }}});
    let initial = resolve_initial_agent_config(&Value::Null, &prefs, &providers);
    assert_eq!(initial["model"], "available");
    assert_eq!(initial["thinkingOptionId"], "high");
    let choice = apply_user_model_choice(&initial, "custom", "hidden", &prefs, &providers);
    assert_eq!(choice["model"], "available");
    let saved = remember_submitted_selection(
        &prefs,
        &json!({"provider":"custom","model":"shortcut"}),
        &providers,
    );
    assert_eq!(saved["providerPreferences"]["custom"]["model"], "available");
}

#[test]
fn alias_and_default_choices_use_the_first_selectable_canonical_rows_options() {
    let providers = [json!({"provider":"custom","status":"ready","models":[
        {"id":"one","isSelectable":false,"defaultThinkingOptionId":"hidden"},
        {"id":"one","aliases":["old"],"thinkingOptions":[{"id":"low"},{"id":"high"}]},
        {"id":"one","aliases":["shortcut"],"isDefault":true,"defaultThinkingOptionId":"later"}
    ]})];
    let prefs = json!({"providerPreferences":{"custom":{"thinkingByModel":{"old":"high"}}}});
    let initial = json!({"provider":"custom","model":"default"});
    for selected in [
        resolve_initial_agent_config(&initial, &prefs, &providers),
        apply_user_model_choice(&Value::Null, "custom", "shortcut", &prefs, &providers),
        apply_profile_choice(
            &json!({"provider":"custom","model":"removed"}),
            &prefs,
            &providers,
        ),
    ] {
        assert_eq!(selected["model"], "one");
        assert_eq!(selected["thinkingOptionId"], "high");
    }
    let unknown = json!({"provider":"custom","model":"removed"});
    assert_eq!(
        resolve_initial_agent_config(&unknown, &prefs, &providers),
        unknown
    );
    assert_eq!(resolve_initial_agent_config(&initial, &prefs, &[]), initial);
}

#[test]
fn removed_preferences_follow_advertised_defaults_only_when_ready() {
    let mut catalog = [
        json!({"provider":"custom","status":"loading","defaultModeId":"ask",
        "modes":[{"id":"plan"},{"id":"ask"}],
        "models":[{"id":"hidden","isSelectable":false},{"id":"current","aliases":["native"],
            "thinkingOptions":[{"id":"low"},{"id":"normal","isDefault":true}]}]}),
    ];
    let old =
        json!({"provider":"custom","modeId":"auto","model":"native","thinkingOptionId":"retired"});
    assert_eq!(effective_submit_config(&old, &catalog), old);
    catalog[0]["status"] = json!("ready");
    for selection in [
        resolve_initial_agent_config(&old, &Value::Null, &catalog),
        apply_profile_choice(&old, &Value::Null, &catalog),
        effective_submit_config(&old, &catalog),
    ] {
        assert_eq!(selection["modeId"], "ask");
        assert_eq!(selection["thinkingOptionId"], "normal");
    }
    let explicit = json!({"provider":"custom","model":"outside-catalog","modeId":"plan","thinkingOptionId":"deep"});
    assert_eq!(effective_submit_config(&explicit, &catalog), explicit);
    assert_eq!(
        effective_submit_config(&json!({"provider":"custom"}), &catalog)["model"],
        "current"
    );
}

#[test]
fn removed_speed_and_malformed_toggles_never_override_the_native_selection() {
    let features = [
        json!({"type":"select","id":"speed","value":"base","options":[{"id":"base"},{"id":"extra"}]}),
        json!({"type":"toggle","id":"fast","value":false}),
    ];
    let prefs = json!({"speed":"extra","fast":true});
    let local = json!({"speed":"removed","fast":"false"});
    assert_eq!(resolve_feature_values(&features, &prefs, &local), json!({}));
    assert_eq!(
        resolve_feature_values(&features, &local, &Value::Null),
        json!({})
    );
    let config = json!({"featureValues":local});
    assert_eq!(feature_value(&config, &features[0]), "base");
    assert_eq!(feature_value(&config, &features[1]), false);
    assert_eq!(
        resolve_feature_values(&features, &prefs, &json!({"fast":false})),
        json!({"speed":"extra","fast":false})
    );
}

/// provider-selection.ts resolveSubmissionReadiness: the localization key of the first
/// reason a draft cannot be created yet, or None.
pub fn draft_submission_blocker(
    config: &Value,
    providers: &[Value],
    connected: bool,
    catalog_loading: bool,
) -> Option<&'static str> {
    if !connected {
        return Some("providerSelection.readiness.hostDisconnected");
    }
    if providers.is_empty() {
        return Some("providerSelection.readiness.noProviders");
    }
    let provider = s(get(config, "provider"));
    if provider.is_empty() {
        return Some("providerSelection.selectModel");
    }
    if catalog_loading
        || entry(providers, provider).is_some_and(|e| s(get(e, "status")) == "loading")
    {
        return Some("providerSelection.readiness.modelDefaultsLoading");
    }
    None
}

/// settings_forms.dart providerEntries: the snapshot's entries; a compact snapshot expands
/// each model's `thinkingSet` index into its `thinkingOptions` and stamps `provider`.
pub fn provider_entries(payload: &Value) -> Vec<Value> {
    let compact = get(payload, "compactSnapshot");
    if !non_empty_obj(compact) {
        return list_ref(get(payload, "entries"))
            .iter()
            .map(|e| Value::Object(obj(e)))
            .collect();
    }
    let sets = list_ref(get(compact, "thinkingSets"));
    list_ref(get(compact, "entries"))
        .iter()
        .map(|value| {
            let mut entry = obj(value);
            let provider = entry.get("provider").cloned().unwrap_or(Value::Null);
            if let Some(models) = entry.get_mut("models").and_then(Value::as_array_mut) {
                for model in models {
                    set(model, "provider", provider.clone());
                    if let Some(index) = model["thinkingSet"].as_u64()
                        && let Some(set) = usize::try_from(index).ok().and_then(|i| sets.get(i))
                    {
                        model["thinkingOptions"] = set["options"].clone();
                    }
                }
            } else {
                entry.insert("models".into(), Value::Array(Vec::new()));
            }
            Value::Object(entry)
        })
        .collect()
}
