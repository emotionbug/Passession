use crate::providers::manifest::CatalogModes;
use anyhow::{Result, bail};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::LazyLock,
};

// Kept in the same order as server/agent/providers/claude/model-manifest.ts.
struct Model {
    id: &'static str,
    label: &'static str,
    description: &'static str,
    minimum: Option<[u64; 3]>,
    priority: u8,
    context: u64,
    effort: u8,
    medium: bool,
    off: bool,
    fast: bool,
    discovery: bool,
}
macro_rules! model {
    ($id:literal,$label:literal,$description:literal,$minimum:expr,$priority:literal,$context:literal,$effort:literal,$medium:literal,$off:literal,$fast:literal,$discovery:literal) => {
        Model {
            id: $id,
            label: $label,
            description: $description,
            minimum: $minimum,
            priority: $priority,
            context: $context,
            effort: $effort,
            medium: $medium,
            off: $off,
            fast: $fast,
            discovery: $discovery,
        }
    };
}
static MODELS: &[Model] = &[
    model!(
        "claude-opus-5-5",
        "Opus 5.5",
        "Opus 5.5 · Latest release",
        Some([2, 1, 280]),
        3,
        1000000,
        5,
        true,
        false,
        true,
        false
    ),
    model!(
        "claude-opus-5",
        "Opus 5",
        "Opus 5 · Previous release",
        Some([2, 1, 219]),
        2,
        1000000,
        5,
        false,
        true,
        true,
        false
    ),
    model!(
        "claude-mythos-5-1",
        "Mythos 5.1",
        "Mythos 5.1 · Requires verified access",
        None,
        0,
        1000000,
        5,
        false,
        false,
        false,
        true
    ),
    model!(
        "claude-fable-5-1",
        "Fable 5.1",
        "Fable 5.1 · Most powerful model",
        Some([2, 1, 257]),
        0,
        1000000,
        5,
        false,
        false,
        false,
        false
    ),
    model!(
        "claude-fable-5",
        "Fable 5",
        "Fable 5 · Previous release",
        Some([2, 1, 169]),
        0,
        1000000,
        5,
        false,
        false,
        false,
        false
    ),
    model!(
        "claude-opus-4-8[1m]",
        "Opus 4.8 1M",
        "Opus 4.8 with 1M context window",
        None,
        0,
        1000000,
        5,
        false,
        true,
        true,
        false
    ),
    model!(
        "claude-opus-4-8",
        "Opus 4.8",
        "Opus 4.8 · Previous release",
        None,
        1,
        200000,
        5,
        false,
        true,
        true,
        false
    ),
    model!(
        "claude-sonnet-5-5",
        "Sonnet 5.5",
        "Sonnet 5.5 · Best for everyday tasks",
        Some([2, 1, 284]),
        0,
        1000000,
        5,
        true,
        false,
        false,
        false
    ),
    model!(
        "claude-sonnet-5",
        "Sonnet 5",
        "Sonnet 5 · Previous release",
        None,
        0,
        200000,
        5,
        false,
        true,
        false,
        false
    ),
    model!(
        "claude-sonnet-5[1m]",
        "Sonnet 5 1M",
        "Sonnet 5 with 1M context window",
        None,
        0,
        1000000,
        5,
        false,
        true,
        false,
        false
    ),
    model!(
        "claude-opus-4-7[1m]",
        "Opus 4.7 1M",
        "Opus 4.7 with 1M context window",
        None,
        0,
        1000000,
        5,
        false,
        true,
        true,
        false
    ),
    model!(
        "claude-opus-4-7",
        "Opus 4.7",
        "Opus 4.7 · Previous release",
        None,
        0,
        200000,
        5,
        false,
        true,
        true,
        false
    ),
    model!(
        "claude-opus-4-6[1m]",
        "Opus 4.6 1M",
        "Opus 4.6 with 1M context window",
        None,
        0,
        1000000,
        4,
        false,
        true,
        true,
        false
    ),
    model!(
        "claude-opus-4-6",
        "Opus 4.6",
        "Opus 4.6 · Most capable for complex work",
        None,
        0,
        200000,
        4,
        false,
        true,
        true,
        false
    ),
    model!(
        "claude-sonnet-4-6[1m]",
        "Sonnet 4.6 1M",
        "Sonnet 4.6 with 1M context window",
        None,
        0,
        1000000,
        4,
        false,
        true,
        false,
        false
    ),
    model!(
        "claude-sonnet-4-6",
        "Sonnet 4.6",
        "Sonnet 4.6 · Best for everyday tasks",
        None,
        0,
        200000,
        4,
        false,
        true,
        false,
        false
    ),
    model!(
        "claude-haiku-5-5",
        "Haiku 5.5",
        "Haiku 5.5 · Fastest for quick answers",
        Some([2, 1, 293]),
        0,
        1000000,
        5,
        true,
        true,
        false,
        false
    ),
    model!(
        "claude-haiku-4-5",
        "Haiku 4.5",
        "Haiku 4.5 · Previous release",
        None,
        0,
        200000,
        0,
        false,
        false,
        false,
        false
    ),
];
static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(\d+)\.(\d+)\.(\d+)\s+\(Claude Code\)").unwrap());
static MANIFEST_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:claude[-_ ])?([a-z]+)[-_ ]+(\d+)(?:[-.](\d+))?(?:\[1m\])?(?:[-_ ]+\d{8})?(?:\[1m\])?$").unwrap()
});
// Runtime IDs can have a provider path, Vertex date or Bedrock revision. Match
// the whole tail so a custom deployment or a newer release isn't a known model.
static RUNTIME_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[./:])claude[-_ ]([a-z]+)[-_ ]+(\d+)(?:[-.](\d+))?(?:\[1m\])?(?:[-_ @]+\d{8})?(?:-v\d+)?(?::[\w-]+)?(?:\[1m\])?$").unwrap()
});

/// Executable wrappers may print their own version; require Claude Code's marker.
pub fn executable_version(value: &str) -> Option<[u64; 3]> {
    let caps = VERSION.captures(value)?;
    Some([
        caps[1].parse().ok()?,
        caps[2].parse().ok()?,
        caps[3].parse().ok()?,
    ])
}

fn normalize_match(value: &str, regex: &Regex) -> Option<&'static str> {
    let caps = regex.captures(value)?;
    let mut base = format!("claude-{}-{}", caps[1].to_ascii_lowercase(), &caps[2]);
    // A release date isn't a minor version. An unknown minor isn't the major release.
    if let Some(minor) = caps.get(3).filter(|m| m.len() != 8) {
        base.push('-');
        base.push_str(minor.as_str());
    }
    if caps[0].contains("[1m]") || caps[0].contains("[1M]") {
        let suffixed = format!("{base}[1m]");
        if let Some(model) = MODELS.iter().find(|m| m.id == suffixed) {
            return Some(model.id);
        }
    }
    MODELS.iter().find(|m| m.id == base).map(|m| m.id)
}

pub(crate) fn model_family_label(family: &str) -> Option<&'static str> {
    MODELS.iter().find_map(|model| {
        let (name, _) = model.id.strip_prefix("claude-")?.split_once('-')?;
        (family == name)
            .then_some(model.label)?
            .split_whitespace()
            .next()
    })
}

pub fn normalize_manifest_model_id(value: Option<&str>) -> Option<&'static str> {
    let value = value?.trim();
    MODELS
        .iter()
        .find(|m| m.id == value)
        .map(|m| m.id)
        .or_else(|| normalize_match(value, &MANIFEST_ID))
}
pub fn normalize_runtime_model_id(value: Option<&str>) -> Option<&'static str> {
    normalize_manifest_model_id(value).or_else(|| normalize_match(value?.trim(), &RUNTIME_ID))
}
pub fn observed_model_id(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    if value.is_empty() || value == "<synthetic>" {
        return None;
    }
    Some(
        normalize_runtime_model_id(Some(value))
            .unwrap_or(value)
            .to_owned(),
    )
}
fn extended_context(id: &str) -> bool {
    id.ends_with("[1m]") || id.ends_with("[1M]")
}
pub fn context_window(value: Option<&str>) -> Option<u64> {
    if extended_context(value?.trim()) {
        return Some(1000000);
    }
    let id = normalize_runtime_model_id(value)?;
    MODELS.iter().find(|m| m.id == id).map(|m| m.context)
}
pub fn model_label(value: Option<&str>) -> Option<&'static str> {
    let id = normalize_runtime_model_id(value)?;
    MODELS
        .iter()
        .find(|model| model.id == id)
        .map(|model| model.label)
}
fn manifest_model(value: Option<&str>) -> Option<&'static Model> {
    let id = normalize_manifest_model_id(value)?;
    MODELS.iter().find(|m| m.id == id)
}
pub fn supports_fast(model: Option<&str>) -> bool {
    manifest_model(model).is_some_and(|m| m.fast)
}
const EFFORTS: &[(&str, &str)] = &[
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra High"),
    ("max", "Max"),
    ("ultracode", "Ultra Code"),
];

fn default_effort(medium: bool) -> &'static str {
    if medium { "medium" } else { "high" }
}

pub fn disabled_thinking_fallback(model: Option<&str>) -> Option<&'static str> {
    manifest_model(model)
        .filter(|m| m.effort > 0)
        .map(|m| default_effort(m.medium))
}
pub fn validate_thinking(model: Option<&str>, option: Option<&str>) -> Result<()> {
    match option {
        None | Some("" | "default") => Ok(()),
        Some(id) if EFFORTS.iter().any(|&(effort, _)| effort == id) => Ok(()),
        Some("off") if manifest_model(model).is_some_and(|m| m.off) => Ok(()),
        Some("off") => bail!(
            "Thinking option 'off' is not available for model '{}'",
            model.unwrap_or("default")
        ),
        Some(option) => bail!("Unknown thinking option: {option}"),
    }
}
fn thinking_options(effort: u8, off: bool, medium: bool) -> Vec<Value> {
    let mut result = Vec::new();
    if off {
        result.push(json!({"id":"off","label":"Off"}));
    }
    for &(id, label) in EFFORTS {
        if matches!(id, "xhigh" | "ultracode") && effort != 5 {
            continue;
        }
        let mut value = json!({"id":id,"label":label});
        if id == default_effort(medium) {
            value["isDefault"] = true.into();
        }
        result.push(value);
    }
    result
}
fn apply_capabilities(row: &mut Value, model: Option<&Model>) {
    if row.get("contextWindowMaxTokens").is_none() {
        if row["id"].as_str().is_some_and(extended_context) {
            row["contextWindowMaxTokens"] = 1_000_000.into();
        } else if let Some(model) = model {
            row["contextWindowMaxTokens"] = model.context.into();
        }
    }
    if let Some(model) = model
        && model.effort > 0
        && row.get("thinkingOptions").is_none()
    {
        row["thinkingOptions"] = thinking_options(model.effort, model.off, model.medium).into();
        if row.get("defaultThinkingOptionId").is_none() {
            row["defaultThinkingOptionId"] = default_effort(model.medium).into();
        }
    }
}

fn manifest_models(version: Option<[u64; 3]>, discovered: &BTreeSet<&str>) -> Vec<Value> {
    let available: Vec<_> = MODELS
        .iter()
        .filter(|m| {
            version.zip(m.minimum).is_none_or(|(v, min)| v >= min)
                && (!m.discovery || discovered.contains(m.id))
        })
        .collect();
    let default = available
        .iter()
        .filter(|m| m.priority > 0)
        .max_by_key(|m| m.priority)
        .map(|m| m.id);
    let mut result = Vec::new();
    for model in available {
        let mut value = json!({"provider":"claude","id":model.id,"label":model.label,"description":model.description});
        apply_capabilities(&mut value, Some(model));
        if Some(model.id) == default {
            value["isDefault"] = true.into();
        }
        if model.id == "claude-fable-5" {
            value["aliases"] = json!(["claude-fable-5[1m]"]);
            result.push(value.clone());
            value["id"] = "claude-fable-5[1m]".into();
            value.as_object_mut().unwrap().remove("aliases");
            value.as_object_mut().unwrap().remove("isDefault");
            value["isSelectable"] = false.into();
        }
        result.push(value);
    }
    result
}
pub fn resolve_configured_model(mut model: Value) -> Value {
    let found = manifest_model(model["id"].as_str());
    apply_capabilities(&mut model, found);
    if found.is_none() && model.get("thinkingOptions").is_none() {
        model["thinkingOptions"] = thinking_options(4, false, false).into();
    }
    model
}
fn merge_settings_models(
    mut models: Vec<Value>,
    settings: &Value,
    version: Option<[u64; 3]>,
) -> Vec<Value> {
    let mut add = |value: &Value, key: &str| {
        let Some(id) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        if let Some(existing) = models.iter_mut().find(|m| m["id"] == id) {
            if existing["isSelectable"] == false {
                existing["isSelectable"] = true.into();
                existing["label"] = id.into();
                existing["description"] = format!("From Claude settings.json {key}").into();
            }
            return;
        }
        let mut row = json!({"provider":"claude","id":id,"label":id,"description":format!("From Claude settings.json {key}")});
        // Keep the exact launch ID, even for a dated release or compatibility alias.
        let known = manifest_model(Some(id))
            .filter(|model| version.zip(model.minimum).is_none_or(|(v, min)| v >= min));
        apply_capabilities(&mut row, known);
        models.push(row);
    };
    add(&settings["model"], "model");
    if let Some(env) = settings["env"].as_object() {
        for (key, value) in env {
            let family = key
                .strip_prefix("ANTHROPIC_DEFAULT_")
                .and_then(|s| s.strip_suffix("_MODEL"));
            if matches!(
                key.as_str(),
                "ANTHROPIC_MODEL" | "ANTHROPIC_DEFAULT_MODEL" | "ANTHROPIC_SMALL_FAST_MODEL"
            ) || family.is_some_and(|name| {
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            }) {
                add(value, &format!("env.{key}"));
            }
        }
    }
    models
}
fn runtime_models(version: Option<[u64; 3]>, initialize: &Value) -> Vec<Value> {
    let mut discovered = BTreeSet::new();
    let mut additional = Vec::new();
    for model in initialize["models"].as_array().into_iter().flatten() {
        let Some(id) = model["resolvedModel"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| model["value"].as_str())
            .map(str::trim)
        else {
            continue;
        };
        if let Some(known) = normalize_runtime_model_id(Some(id)) {
            discovered.insert(known);
        } else if id.starts_with("claude-") && MANIFEST_ID.is_match(id) && discovered.insert(id) {
            // Preserve a newly advertised concrete ID, not a selector like "default".
            // Do not borrow another model's context, effort or fast-mode capabilities.
            let label = model["displayName"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(id);
            let mut row = json!({"provider":"claude","id":id,"label":label});
            if let Some(description) = model["description"].as_str() {
                row["description"] = description.into();
            }
            apply_capabilities(&mut row, None);
            // The launcher pairs --effort with --thinking adaptive. Ultra Code
            // also changes settings and is not a native effort level.
            if model["supportsEffort"] != false
                && model["supportsAdaptiveThinking"] != false
                && let Some(levels) = model["supportedEffortLevels"].as_array()
            {
                let options: Vec<_> = EFFORTS
                    .iter()
                    .filter(|&&(id, _)| id != "ultracode" && levels.iter().any(|v| v == id))
                    .map(|&(id, label)| json!({"id":id,"label":label}))
                    .collect();
                if !options.is_empty() {
                    row["thinkingOptions"] = options.into();
                }
            }
            additional.push(row);
        }
    }
    let mut models = manifest_models(version, &discovered);
    models.extend(additional);
    models
}

pub async fn catalog(
    config_dir: &Path,
    version: Option<[u64; 3]>,
    initialize: &Value,
    env: &BTreeMap<String, String>,
) -> Value {
    let models = runtime_models(version, initialize);
    let settings = match tokio::fs::read(config_dir.join("settings.json")).await {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    };
    mode_catalog(env).catalog(merge_settings_models(models, &settings, version))
}

pub(crate) fn external_transport(
    env: &BTreeMap<String, String>,
) -> Option<(&'static str, &'static str)> {
    for (key, label) in [
        ("CLAUDE_CODE_USE_BEDROCK", "Bedrock"),
        ("CLAUDE_CODE_USE_VERTEX", "Vertex"),
    ] {
        if env.get(key).is_some_and(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "" | "0" | "false" | "no" | "off"
            )
        }) {
            return Some((key, label));
        }
    }
    None
}

const ASK_MODE: &str = "default";

pub(super) fn launch_mode(config: &Value) -> &str {
    config["modeId"]
        .as_str()
        .filter(|mode| !mode.is_empty())
        .unwrap_or(ASK_MODE)
}

pub(super) fn mode_catalog(env: &BTreeMap<String, String>) -> CatalogModes {
    CatalogModes::for_provider("claude", external_transport(env).map(|_| "auto"), ASK_MODE)
}
pub fn features(config: &Value) -> Vec<Value> {
    if !supports_fast(config["model"].as_str()) {
        return vec![];
    }
    vec![
        json!({"type":"toggle","id":"fast_mode","label":"Fast","description":"Lower latency Opus responses at higher token cost","tooltip":"Toggle fast mode","icon":"zap","value":config["featureValues"]["fast_mode"] == true}),
    ]
}
pub fn commands(initialize: &Value) -> Vec<Value> {
    let mut commands = BTreeMap::new();
    for command in initialize["commands"].as_array().into_iter().flatten() {
        let Some(name) = command["name"].as_str() else {
            continue;
        };
        commands.entry(name.to_owned()).or_insert_with(|| {
            let root = matches!(
                name,
                "clear"
                    | "compact"
                    | "context"
                    | "debug"
                    | "extra-usage"
                    | "heapdump"
                    | "init"
                    | "loop"
                    | "schedule"
                    | "usage"
            );
            let mut value = json!({"name":name,"kind":if root {"command"} else {"skill"}});
            for key in ["description", "argumentHint"] {
                if let Some(field) = command.get(key) {
                    value[key] = field.clone();
                }
            }
            value
        });
    }
    commands.entry("rewind".into()).or_insert_with(|| json!({"name":"rewind","description":"Rewind tracked files to a previous user message","argumentHint":"[user_message_uuid]"}));
    commands.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_discovery_preserves_new_versions_but_not_aliases_or_gated_models() {
        let init = json!({"models":[
            {"value":"default"},
            {"value":"opus","resolvedModel":"claude-opus-5-9","displayName":"Next Opus"},
            {"value":"claude-opus-5-9"},
            {"value":"claude-opus-5-5"},
            {"value":"claude-mythos-5-1"},
            {"value":"claude-newfamily-6"}
        ]});
        let models = runtime_models(Some([2, 1, 250]), &init);
        let next: Vec<_> = models
            .iter()
            .filter(|m| m["id"] == "claude-opus-5-9")
            .collect();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0]["label"], "Next Opus");
        assert!(next[0].get("thinkingOptions").is_none());
        assert_eq!(context_window(Some("claude-opus-5-9")), None);
        assert!(models.iter().any(|m| m["id"] == "claude-mythos-5-1"));
        assert!(models.iter().any(|m| m["id"] == "claude-newfamily-6"));
        assert!(
            !models
                .iter()
                .any(|m| m["id"] == "claude-opus-5-5" || m["id"] == "default")
        );
        assert_eq!(
            normalize_runtime_model_id(Some("us.anthropic.claude-opus-5-20261201-v1:0")),
            Some("claude-opus-5")
        );
        assert_eq!(
            normalize_runtime_model_id(Some("claude-sonnet-4-6[1m]")),
            Some("claude-sonnet-4-6[1m]")
        );
        assert_eq!(executable_version("wrapper 8.9.1"), None);
        assert_eq!(
            executable_version("wrapper 8.9.1\n2.1.280 (Claude Code)"),
            Some([2, 1, 280])
        );
    }

    #[test]
    fn runtime_identity_requires_a_complete_release_not_a_known_prefix() {
        for id in [
            "gateway/claude-opus-5-5-preview",
            "claude-opus-5.5.1",
            "customclaude-mythos-5-1",
            "us.anthropic.claude-opus-5-9-20261201-v1:0",
        ] {
            assert_eq!(observed_model_id(Some(id)).as_deref(), Some(id));
            assert_eq!(context_window(Some(id)), None);
        }
        assert_eq!(
            normalize_runtime_model_id(Some("anthropic/claude-sonnet-5@20261201[1M]")),
            Some("claude-sonnet-5[1m]")
        );
        let models = runtime_models(
            Some([2, 1, 256]),
            &json!({"models":[{"value":"claude-mythos-5-1-preview"},{"value":"claude-fable-5-1"}]}),
        );
        assert!(!models.iter().any(|row| matches!(
            row["id"].as_str(),
            Some("claude-mythos-5-1" | "claude-fable-5-1")
        )));
    }

    #[test]
    fn new_models_offer_only_native_efforts_the_launcher_can_use() {
        let init = json!({"models":[
            {"value":"future","resolvedModel":"claude-future-5-2","supportsEffort":true,
             "supportedEffortLevels":["low","xhigh","future","low","ultracode"]},
            {"value":"claude-future-6[1m]","supportsAdaptiveThinking":false,
             "supportedEffortLevels":["medium"]},
            {"value":"claude-future-7","supportsEffort":false,"supportedEffortLevels":["high"]}
        ]});
        let models = runtime_models(None, &init);
        let row = |id: &str| models.iter().find(|m| m["id"] == id).unwrap();
        let future = row("claude-future-5-2");
        assert_eq!(
            future["thinkingOptions"],
            json!([{"id":"low","label":"Low"},{"id":"xhigh","label":"Extra High"}])
        );
        assert!(future.get("defaultThinkingOptionId").is_none());
        assert_eq!(
            row("claude-future-6[1m]")["contextWindowMaxTokens"],
            1_000_000
        );
        for id in ["claude-future-6[1m]", "claude-future-7"] {
            assert!(row(id).get("thinkingOptions").is_none());
        }
    }

    #[test]
    fn settings_and_profiles_keep_exact_ids_and_known_release_capabilities() {
        let id = "claude-sonnet-5-20261201[1M]";
        let alias = "claude-fable-5[1m]";
        let gateway = "gateway/claude-sonnet-5";
        let settings = json!({"model":id,"env":{
            "ANTHROPIC_DEFAULT_MODEL":gateway,
            "ANTHROPIC_DEFAULT_FABLE_MODEL":alias
        }});
        let models = merge_settings_models(runtime_models(None, &Value::Null), &settings, None);
        let row = |id: &str| models.iter().find(|m| m["id"] == id).unwrap();
        let dated = row(id);
        assert_eq!(dated["contextWindowMaxTokens"], 1_000_000);
        assert_eq!(
            dated["thinkingOptions"],
            row("claude-sonnet-5[1m]")["thinkingOptions"]
        );
        assert_eq!(dated["defaultThinkingOptionId"], "high");
        assert!(dated.get("isDefault").is_none());
        assert_eq!(row(alias)["isSelectable"], true);
        assert!(row(gateway).get("thinkingOptions").is_none());
        let profile = resolve_configured_model(json!({"id":id,"thinkingOptions":[]}));
        assert_eq!(profile["id"], id);
        assert_eq!(profile["contextWindowMaxTokens"], 1_000_000);
        assert_eq!(profile["thinkingOptions"], json!([]));
        assert!(profile.get("defaultThinkingOptionId").is_none());
    }

    #[test]
    fn settings_discover_new_model_families_without_importing_unrelated_env() {
        let settings = json!({"env":{
            "ANTHROPIC_DEFAULT_MYTHOS_MODEL":"gateway/first",
            "ANTHROPIC_DEFAULT_FUTURE_MODEL":"gateway/second",
            "ANTHROPIC_MODEL":"gateway/first",
            "ANTHROPIC_DEFAULT_FUTURE_MODEL_NAME":"Not a selector",
            "OTHER_DEFAULT_SONNET_MODEL":"another provider"
        }});
        let models = merge_settings_models(Vec::new(), &settings, None);
        let ids: BTreeSet<_> = models.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, BTreeSet::from(["gateway/first", "gateway/second"]));
    }

    #[test]
    fn transport_restrictions_match_picker_and_launch_validation() {
        for key in ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX"] {
            let env = BTreeMap::from([(key.to_owned(), "1".to_owned())]);
            let modes = mode_catalog(&env);
            assert_eq!(modes.default_id, "default");
            assert!(!modes.available().any(|mode| mode.id == "auto"));
            let error = super::super::options::validate_mode("auto", &env).unwrap_err();
            assert!(error.to_string().contains(key));
            let disabled = BTreeMap::from([(key.to_owned(), "off".to_owned())]);
            assert_eq!(mode_catalog(&disabled).default_id, "auto");
        }
    }
}
