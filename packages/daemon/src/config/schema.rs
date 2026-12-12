use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};

/// The on-disk defaults, rather than the resolved runtime defaults.
pub fn defaults() -> Value {
    json!({
        "version": 1,
        "daemon": {
            "listen": "127.0.0.1:6767",
            "cors": { "allowedOrigins": ["https://app.paseo.sh"] },
            "relay": { "enabled": false },
            "web": { "enabled": false }
        },
        "app": { "baseUrl": "https://app.paseo.sh" }
    })
}

pub fn normalize_persisted(mut value: Value) -> Result<Value> {
    visit(&mut value, Kind::Persisted, None).context("Invalid persisted config")?;
    Ok(value)
}

/// A stored configuration reduced to what this build can use, and what was left out of it
/// as `path: reason`. One setting it does not know or cannot accept does not keep the daemon
/// from starting: a standalone setting is left out, a profile is dropped from its list, and a
/// provider is turned off. Settings that decide who can reach the daemon or which code it
/// loads are never replaced by a default: a problem there is an error, as in
/// `normalize_persisted`. The result always passes `normalize_persisted`.
pub fn recover_persisted(mut value: Value) -> Result<(Value, Vec<String>)> {
    let mut recovery = Recovery::default();
    visit(&mut value, Kind::Persisted, Some(&mut recovery)).context("Invalid persisted config")?;
    Ok((value, recovery.ignored))
}

pub fn normalize_patch(mut value: Value) -> Result<Value> {
    visit(&mut value, Kind::Patch, None).context("Invalid daemon config patch")?;
    // Internal setters share this normalization path but use the full mutable
    // config's strict skills schema; the public patch schema leaves it unknown.
    if let Some(skills) = value.get_mut("skills") {
        visit(skills, Kind::Skills, None).context("skills")?;
    }
    Ok(value)
}

/// ProviderOverrideSchema alone: map-level provider-ID/extends checks belong to
/// normalize_persisted. Unknown override/model/policy properties are stripped.
pub fn normalize_provider(mut value: Value) -> Result<Value> {
    visit(&mut value, Kind::Provider, None)?;
    Ok(value)
}

pub fn validate_persisted_path(field: &str) -> Result<()> {
    let mut kind = Kind::Persisted;
    for part in field.split('.') {
        if part.is_empty() || matches!(part, "__proto__" | "prototype" | "constructor") {
            bail!("Invalid configuration path: {field}");
        }
        // A discriminated union is not an object-shaped editing boundary even
        // when each of its alternatives is an object.
        let fields = if matches!(kind, Kind::SkillSelection) {
            None
        } else {
            shape(kind, &Value::Null).map(|(_, fields)| fields)
        };
        kind = fields.and_then(|fields| fields.iter().find(|(name, _, _)| *name == part))
            .map(|(_, kind, _)| *kind)
            .with_context(|| format!("Unknown configuration path: {field}. Replace its containing object with JSON for dynamic keys."))?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Kind {
    Any,
    Text,
    Nonempty,
    Trimmed,
    Boolean,
    Number,
    Positive,
    Timeout,
    IdleTimeout,
    Version,
    Url,
    Bcrypt,
    Hosts,
    PortRange,
    Enum(&'static [&'static str]),
    Array(&'static Kind),
    NonemptyArray(&'static Kind),
    Record(&'static Kind),
    Persisted,
    Daemon,
    Mcp,
    Web,
    Git,
    Cors,
    Relay,
    ServiceProxy,
    Auth,
    App,
    Worktrees,
    ServicePorts,
    Agents,
    ProviderMap,
    Provider,
    Model,
    ThinkingOption,
    ToolsPolicy,
    Metadata,
    GenerationProvider,
    Skills,
    SkillSelection,
    Features,
    Log,
    ConsoleLog,
    FileLog,
    Rotate,
    AgentProfile,
    TerminalProfile,
    Plugins,
    Plugin,
    Registry,
    Patch,
    PatchRelay,
    PatchMcp,
    PatchProvider,
    PatchModel,
    PatchMetadata,
    PatchGenerationProvider,
}

#[derive(Clone, Copy)]
enum Unknown {
    Strict,
    Strip,
    Keep,
}
type Field = (&'static str, Kind, bool);

// The boolean marks required fields. Missing and explicit null never alias.
fn shape(kind: Kind, value: &Value) -> Option<(Unknown, &'static [Field])> {
    use Kind::*;
    use Unknown::*;
    Some(match kind {
        Persisted => (
            Strip,
            &[
                ("$schema", Text, false),
                ("version", Version, false),
                ("daemon", Daemon, false),
                ("app", App, false),
                ("pluginRegistries", Record(&Registry), false),
                ("pluginsEnabled", Boolean, false),
                ("plugins", Plugins, false),
                ("worktrees", Worktrees, false),
                ("agents", Agents, false),
                ("features", Features, false),
                ("log", Log, false),
            ],
        ),
        Daemon => (
            Strip,
            &[
                ("listen", Text, false),
                ("tray", Boolean, false),
                ("hostnames", Hosts, false),
                ("trustedProxies", Hosts, false),
                ("mcp", Mcp, false),
                ("web", Web, false),
                ("git", Git, false),
                ("enableTerminalAgentHooks", Boolean, false),
                ("appendSystemPrompt", Text, false),
                ("terminalProfiles", Array(&TerminalProfile), false),
                ("agentProfiles", Array(&AgentProfile), false),
                ("cors", Cors, false),
                ("relay", Relay, false),
                ("serviceProxy", ServiceProxy, false),
                ("auth", Auth, false),
            ],
        ),
        Mcp => (
            Keep,
            &[
                ("enabled", Boolean, false),
                ("injectIntoAgents", Boolean, false),
            ],
        ),
        Web => (Strict, &[("enabled", Boolean, false)]),
        Git => (
            Strict,
            &[
                ("maxProcessesPerSecond", Positive, false),
                ("maxProcessConcurrency", Positive, false),
            ],
        ),
        Cors => (Strict, &[("allowedOrigins", Array(&Text), false)]),
        Relay => (
            Strict,
            &[
                ("enabled", Boolean, false),
                ("requireProtectedSecurity", Boolean, false),
                ("endpoint", Text, false),
                ("publicEndpoint", Text, false),
                ("useTls", Boolean, false),
                ("publicUseTls", Boolean, false),
            ],
        ),
        ServiceProxy => (
            Strict,
            &[
                ("enabled", Boolean, false),
                ("listen", Text, false),
                ("publicBaseUrl", Url, false),
            ],
        ),
        Auth => (Strict, &[("password", Bcrypt, false)]),
        App => (Strict, &[("baseUrl", Text, false)]),
        Worktrees => (
            Strict,
            &[
                ("root", Nonempty, false),
                ("servicePorts", ServicePorts, false),
            ],
        ),
        ServicePorts => (
            Strict,
            &[("range", PortRange, false), ("portScript", Trimmed, false)],
        ),
        Agents => (
            Strict,
            &[
                ("providers", ProviderMap, false),
                ("catalogRefreshTimeoutMs", Timeout, false),
                ("idleRuntimeTimeoutMs", IdleTimeout, false),
                ("metadataGeneration", Metadata, false),
                ("skills", Skills, false),
            ],
        ),
        Provider => (
            Strip,
            &[
                ("extends", Text, false),
                ("label", Text, false),
                ("description", Text, false),
                ("command", NonemptyArray(&Nonempty), false),
                ("env", Record(&Text), false),
                ("options", Record(&Any), false),
                ("models", Array(&Model), false),
                ("additionalModels", Array(&Model), false),
                ("disallowedTools", Array(&Text), false),
                ("paseoTools", ToolsPolicy, false),
                ("enabled", Boolean, false),
                ("order", Number, false),
            ],
        ),
        Model => (
            Strip,
            &[
                ("id", Nonempty, true),
                ("label", Nonempty, true),
                ("description", Text, false),
                ("isDefault", Boolean, false),
                ("thinkingOptions", Array(&ThinkingOption), false),
            ],
        ),
        ThinkingOption => (
            Strip,
            &[
                ("id", Text, true),
                ("label", Text, true),
                ("description", Text, false),
                ("isDefault", Boolean, false),
            ],
        ),
        ToolsPolicy => (
            Strip,
            &[
                ("enabled", Boolean, false),
                ("disabledTools", Array(&Text), false),
            ],
        ),
        Metadata => (Strict, &[("providers", Array(&GenerationProvider), false)]),
        GenerationProvider => (
            Strict,
            &[
                ("provider", Nonempty, true),
                ("model", Nonempty, false),
                ("thinkingOptionId", Nonempty, false),
            ],
        ),
        Skills => (Strict, &[("selection", SkillSelection, false)]),
        SkillSelection if value.get("mode").and_then(Value::as_str) == Some("custom") => (
            Strict,
            &[
                ("mode", Enum(&["custom"]), true),
                ("skills", Array(&Text), true),
            ],
        ),
        SkillSelection => (Strict, &[("mode", Enum(&["all"]), true)]),
        Features => (Strip, &[]),
        Log => (
            Strict,
            &[
                (
                    "level",
                    Enum(&["trace", "debug", "info", "warn", "error", "fatal"]),
                    false,
                ),
                ("format", Enum(&["pretty", "json"]), false),
                ("console", ConsoleLog, false),
                ("file", FileLog, false),
            ],
        ),
        ConsoleLog => (
            Strict,
            &[
                (
                    "level",
                    Enum(&["trace", "debug", "info", "warn", "error", "fatal"]),
                    false,
                ),
                ("format", Enum(&["pretty", "json"]), false),
            ],
        ),
        FileLog => (
            Strict,
            &[("path", Nonempty, false), ("rotate", Rotate, false)],
        ),
        Rotate => (
            Strict,
            &[("maxSize", Nonempty, false), ("maxFiles", Positive, false)],
        ),
        AgentProfile => (
            Keep,
            &[
                ("id", Text, true),
                ("name", Text, true),
                ("provider", Text, true),
                ("icon", Text, false),
                ("color", Text, false),
                ("cliDefault", Boolean, false),
                ("model", Text, false),
                ("modeId", Text, false),
                ("thinkingOptionId", Text, false),
                ("featureValues", Record(&Any), false),
                ("notes", Text, false),
            ],
        ),
        TerminalProfile => (
            Keep,
            &[
                ("id", Text, true),
                ("name", Text, true),
                ("command", Text, true),
                ("args", Array(&Text), false),
                ("icon", Text, false),
            ],
        ),
        Plugin => (
            Strict,
            &[
                ("source", Enum(&["directory"]), true),
                ("path", Nonempty, true),
                ("enabled", Boolean, false),
            ],
        ),
        Registry => (Strip, &[("authorization", Nonempty, true)]),
        Patch => (
            Keep,
            &[
                ("relay", PatchRelay, false),
                ("mcp", PatchMcp, false),
                ("web", Web, false),
                ("providers", Record(&PatchProvider), false),
                ("removeProviders", Array(&Nonempty), false),
                ("metadataGeneration", PatchMetadata, false),
                ("idleRuntimeTimeoutMs", IdleTimeout, false),
                ("enableTerminalAgentHooks", Boolean, false),
                ("appendSystemPrompt", Text, false),
                ("terminalProfiles", Array(&TerminalProfile), false),
                ("agentProfiles", Array(&AgentProfile), false),
                ("pluginsEnabled", Boolean, false),
                ("plugins", Plugins, false),
            ],
        ),
        PatchRelay => (
            Keep,
            &[
                ("enabled", Boolean, false),
                ("requireProtectedSecurity", Boolean, false),
            ],
        ),
        PatchMcp => (Keep, &[("injectIntoAgents", Boolean, false)]),
        PatchProvider => (
            Keep,
            &[
                ("paseoTools", ToolsPolicy, false),
                ("enabled", Boolean, false),
                ("additionalModels", Array(&PatchModel), false),
            ],
        ),
        PatchModel => (
            Keep,
            &[
                ("id", Nonempty, true),
                ("label", Nonempty, true),
                ("description", Text, false),
                ("isDefault", Boolean, false),
            ],
        ),
        PatchMetadata => (
            Keep,
            &[("providers", Array(&PatchGenerationProvider), false)],
        ),
        PatchGenerationProvider => (
            Keep,
            &[
                ("provider", Nonempty, true),
                ("model", Nonempty, false),
                ("thinkingOptionId", Nonempty, false),
            ],
        ),
        _ => return None,
    })
}

/// What `recover_persisted` has left out so far, and where its visit is.
#[derive(Default)]
struct Recovery {
    path: Vec<String>,
    ignored: Vec<String>,
    /// A setting that fails closed could not be used: the error reaches the caller instead
    /// of leaving out the section that holds the setting.
    failed_closed: bool,
}

impl Recovery {
    fn ignore(&mut self, key: &str, reason: impl std::fmt::Display) {
        let path = self
            .path
            .iter()
            .map(String::as_str)
            .chain([key])
            .collect::<Vec<_>>()
            .join(".");
        self.ignored.push(format!("{path}: {reason}"));
    }
}

/// Objects whose optional settings each stand alone, so that one can be left out. Any other
/// object is one item (a profile, a provider, a model) and is used whole or not at all.
fn standalone_settings(kind: Kind) -> bool {
    use Kind::*;
    matches!(
        kind,
        Persisted
            | Daemon
            | Git
            | App
            | Worktrees
            | ServicePorts
            | Agents
            | Metadata
            | Skills
            | Log
            | ConsoleLog
            | FileLog
            | Rotate
    )
}

/// Lists whose items stand alone, so that one can be dropped. An item of any other list
/// (a command line, a tool restriction) changes what the rest of the list means.
fn standalone_items(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::TerminalProfile | Kind::AgentProfile | Kind::GenerationProvider
    )
}

/// Settings that decide who can reach the daemon or which code it loads. A stored value
/// that cannot be used there is never replaced by a default.
fn fail_closed(kind: Kind, field: &str) -> bool {
    match kind {
        Kind::Persisted => matches!(
            field,
            "version" | "pluginRegistries" | "pluginsEnabled" | "plugins"
        ),
        Kind::Daemon => matches!(
            field,
            "listen"
                | "hostnames"
                | "trustedProxies"
                | "mcp"
                | "web"
                | "cors"
                | "relay"
                | "serviceProxy"
                | "auth"
        ),
        _ => false,
    }
}

// Normalize owned JSON without cloning secrets or conflating absent, null, and false values.
// With `recovery`, what cannot be used is left out and recorded instead of failing the visit.
fn visit(value: &mut Value, kind: Kind, mut recovery: Option<&mut Recovery>) -> Result<()> {
    if let Some((unknown, fields)) = shape(kind, value) {
        if !standalone_settings(kind) {
            recovery = None;
        }
        let Some(object) = value.as_object_mut() else {
            // The settings in it that fail closed cannot be read either.
            if let Some(recovery) = recovery
                && fields.iter().any(|(name, _, _)| fail_closed(kind, name))
            {
                recovery.failed_closed = true;
            }
            bail!("Expected object");
        };
        if matches!(unknown, Unknown::Strict) {
            let known = |key: &String| fields.iter().any(|(name, _, _)| key == name);
            if let Some(recovery) = recovery.as_deref_mut() {
                let extra: Vec<String> = object.keys().filter(|key| !known(key)).cloned().collect();
                for key in extra {
                    // The stored order of the settings that stay is what a later save writes.
                    object.shift_remove(&key);
                    recovery.ignore(&key, "Unrecognized key");
                }
            } else if let Some(key) = object.keys().find(|key| !known(key)) {
                bail!("Unrecognized key: {key}");
            }
        }
        for (name, _, required) in fields {
            if *required && !object.contains_key(*name) {
                bail!("{name}: Required");
            }
        }
        if matches!(unknown, Unknown::Strip) {
            object.retain(|key, _| fields.iter().any(|(name, _, _)| key == name));
        }
        for (name, child_kind, required) in fields {
            let Some(child) = object.get_mut(*name) else {
                continue;
            };
            match recovery.as_deref_mut() {
                Some(recovery) if !*required && !fail_closed(kind, name) => {
                    recovery.path.push((*name).to_owned());
                    let visited = visit(child, *child_kind, Some(&mut *recovery));
                    recovery.path.pop();
                    match visited {
                        Ok(()) => {}
                        Err(error) if recovery.failed_closed => {
                            return Err(error.context((*name).to_owned()));
                        }
                        Err(error) => {
                            recovery.ignore(name, format!("{error:#}"));
                            object.shift_remove(*name);
                        }
                    }
                }
                tolerant => {
                    let visited = visit(child, *child_kind, None);
                    if let (Some(recovery), Err(_)) = (tolerant, &visited) {
                        recovery.failed_closed = true;
                    }
                    visited.with_context(|| (*name).to_owned())?;
                }
            }
        }
        // Zod 4 applies defaults inside optional fields, including
        // MutableMetadataGenerationConfigSchema.partial().
        if matches!(kind, Kind::PatchMetadata) {
            object
                .entry("providers")
                .or_insert_with(|| Value::Array(Vec::new()));
        }
        if matches!(kind, Kind::ServicePorts)
            && object.get("range").is_none()
            && object.get("portScript").is_none()
        {
            bail!("Expected range or portScript");
        }
        return Ok(());
    }
    use Kind::*;
    match kind {
        Array(child_kind) | NonemptyArray(child_kind) => {
            let array = value.as_array_mut().context("Expected array")?;
            if matches!(kind, NonemptyArray(_)) && array.is_empty() {
                bail!("Array must contain at least 1 element(s)");
            }
            match recovery {
                Some(recovery) if standalone_items(*child_kind) => {
                    // Positions as stored, so that a report names the item in the file.
                    let mut stored = 0;
                    array.retain_mut(|child| {
                        let visited = visit(child, *child_kind, None);
                        if let Err(error) = &visited {
                            recovery.ignore(&stored.to_string(), format!("{error:#}"));
                        }
                        stored += 1;
                        visited.is_ok()
                    });
                }
                _ => {
                    for (index, child) in array.iter_mut().enumerate() {
                        visit(child, *child_kind, None).with_context(|| index.to_string())?;
                    }
                }
            }
        }
        ProviderMap if recovery.is_some() => {
            let recovery = recovery.expect("checked by the guard");
            let object = value.as_object_mut().context("Expected object")?;
            let ids: Vec<String> = object.keys().cloned().collect();
            for id in ids {
                let checked = if valid_id(&id) {
                    let entry = object.get_mut(&id).expect("listed key");
                    visit(entry, Provider, None).and_then(|()| refine_provider(&id, entry))
                } else {
                    Err(anyhow!(
                        "Provider ID \"{id}\" must match /^[a-z][a-z0-9-]*$/."
                    ))
                };
                let Err(error) = checked else {
                    continue;
                };
                recovery.ignore(&id, format!("{error:#}"));
                // Settings that cannot be used turn their provider off: its defaults could
                // launch another command or drop a tool restriction the entry asked for.
                if valid_id(&id) {
                    object.insert(id, json!({"enabled": false}));
                } else {
                    object.shift_remove(&id);
                }
            }
        }
        Record(_) | ProviderMap | Plugins => {
            let child_kind = match kind {
                Record(child) => *child,
                ProviderMap => Provider,
                _ => Plugin,
            };
            let object = value.as_object_mut().context("Expected object")?;
            if matches!(kind, ProviderMap | Plugins) {
                for key in object.keys() {
                    if !valid_id(key) {
                        if matches!(kind, ProviderMap) {
                            bail!("Provider ID \"{key}\" must match /^[a-z][a-z0-9-]*$/.");
                        }
                        bail!("Invalid plugin ID: {key}");
                    }
                }
            }
            for (key, child) in object.iter_mut() {
                visit(child, child_kind, None).with_context(|| key.clone())?;
            }
            if matches!(kind, ProviderMap) {
                refine_providers(object)?;
            }
        }
        _ => {
            validate_leaf(value, kind)?;
            if matches!(kind, Trimmed | PortRange)
                && let Value::String(text) = value
            {
                let trimmed = js_trim(text);
                if trimmed.len() != text.len() {
                    *text = trimmed.to_owned();
                }
            }
        }
    }
    Ok(())
}

fn validate_leaf(value: &Value, kind: Kind) -> Result<()> {
    use Kind::*;
    match kind {
        Any => {}
        Text | Nonempty | Trimmed | PortRange | Url | Bcrypt | Enum(_) => {
            let text = value.as_str().context("Expected string")?;
            match kind {
                Nonempty if text.is_empty() => bail!("String must contain at least 1 character(s)"),
                Trimmed if js_trim(text).is_empty() => {
                    bail!("String must contain at least 1 character(s)")
                }
                Enum(values) if !values.contains(&text) => {
                    bail!("Expected one of {}", values.join(", "))
                }
                Url => {
                    url::Url::parse(text).context("Invalid URL")?;
                }
                Bcrypt if !valid_bcrypt(text) => bail!("Expected a bcrypt hash"),
                PortRange => validate_port_range(js_trim(text))?,
                _ => {}
            }
        }
        Boolean if !value.is_boolean() => bail!("Expected boolean"),
        Boolean => {}
        Number | Positive | Timeout | IdleTimeout => {
            let number = value
                .as_f64()
                .filter(|n| n.is_finite())
                .context("Expected number")?;
            if !matches!(kind, Number)
                && (number.fract() != 0.0 || number.abs() > 9_007_199_254_740_991.0)
            {
                bail!("Expected safe integer");
            }
            if matches!(kind, Positive | Timeout) && number <= 0.0 {
                bail!("Number must be greater than 0");
            }
            if matches!(kind, IdleTimeout) && number < 0.0 {
                bail!("Number must be greater than or equal to 0");
            }
            if matches!(kind, Timeout | IdleTimeout) && number > 2_147_483_647.0 {
                bail!("Number must be less than or equal to 2147483647");
            }
        }
        Version if value.as_f64() != Some(1.0) => bail!("Expected literal 1"),
        Version => {}
        Hosts => {
            if value == &Value::Bool(true) {
                return Ok(());
            }
            let hosts = value
                .as_array()
                .context("Expected true or an array of strings")?;
            for host in hosts {
                validate_leaf(host, Text)?;
            }
        }
        _ => unreachable!("object and collection schemas are handled by visit"),
    }
    Ok(())
}

// ECMAScript String.trim whitespace (Rust trim also removes U+0085, which JS does not).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c| {
        matches!(c,
        '\u{0009}'..='\u{000d}' | '\u{0020}' | '\u{00a0}' | '\u{1680}' |
        '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' |
        '\u{205f}' | '\u{3000}' | '\u{feff}')
    })
}

fn valid_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_bcrypt(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 60
        && &bytes[..2] == b"$2"
        && matches!(bytes[2], b'a' | b'b' | b'y')
        && bytes[3] == b'$'
        && bytes[4].is_ascii_digit()
        && bytes[5].is_ascii_digit()
        && bytes[6] == b'$'
        && bytes[7..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'/'))
}

fn validate_port_range(text: &str) -> Result<()> {
    let Some((start, end)) = text.split_once('-') else {
        bail!("Expected an inclusive TCP port range from 1-65535");
    };
    let parse = |part: &str| -> Option<u32> {
        if part.is_empty() || part.len() > 5 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    match (parse(start), parse(end)) {
        (Some(start), Some(end)) if start >= 1 && end <= 65_535 && start <= end => Ok(()),
        _ => bail!("Expected an inclusive TCP port range from 1-65535"),
    }
}

const BUILTINS: &[&str] = &["claude", "codex", "copilot", "opencode", "pi", "omp"];
fn refine_providers(providers: &Map<String, Value>) -> Result<()> {
    providers
        .iter()
        .try_for_each(|(id, value)| refine_provider(id, value))
}

fn refine_provider(id: &str, value: &Value) -> Result<()> {
    let extends = value
        .get("extends")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(extends) = extends {
        if !BUILTINS.contains(&id)
            && value
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
        {
            bail!("Custom provider \"{id}\" must declare label.");
        }
        if !BUILTINS.contains(&extends) && extends != "acp" {
            bail!("Provider \"{id}\" extends unknown provider \"{extends}\".");
        }
        if extends == "acp" && value.get("command").is_none() {
            bail!("Provider \"{id}\" extending \"acp\" must declare command.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_absence_are_distinct() {
        assert_eq!(normalize_persisted(json!({})).unwrap(), json!({}));
        assert_eq!(normalize_persisted(defaults()).unwrap(), defaults());
        assert!(normalize_persisted(json!({"daemon": null})).is_err());
        assert!(normalize_persisted(json!({"daemon": {"mcp": {"enabled": null}}})).is_err());
    }

    #[test]
    fn profile_passthrough_preserves_null_and_false_feature_values() {
        let profile = json!({"id": "", "name": "", "provider": "pi", "modeId": "",
            "cliDefault": false, "featureValues": {"unset": null, "off": false}, "future": null});
        let value =
            normalize_patch(json!({"agentProfiles": [profile.clone()], "future": false})).unwrap();
        assert_eq!(value["agentProfiles"][0], profile);
        assert_eq!(value["future"], false);
    }

    #[test]
    fn strict_passthrough_and_strip_are_distinct() {
        assert!(normalize_persisted(json!({"daemon": {"git": {"future": true}}})).is_err());
        assert_eq!(
            normalize_persisted(json!({"future": true})).unwrap(),
            json!({})
        );
        let value = normalize_persisted(json!({
            "daemon": {"mcp": {"future": null}},
            "pluginRegistries": {"opaque": {"authorization": "private", "future": true}},
            "agents": {"providers": {"pi": {"future": true, "paseoTools": {"enabled": false, "future": true}}}}
        })).unwrap();
        assert_eq!(value["daemon"]["mcp"]["future"], Value::Null);
        assert_eq!(
            value["pluginRegistries"]["opaque"],
            json!({"authorization": "private"})
        );
        assert_eq!(
            value["agents"]["providers"]["pi"],
            json!({"paseoTools": {"enabled": false}})
        );
        let value = normalize_patch(json!({"mcp": {"enabled": "passthrough"},
            "providers": {"any.key": {"command": null, "paseoTools": {"future": true}}}}))
        .unwrap();
        assert_eq!(
            value,
            json!({"mcp": {"enabled": "passthrough"},
            "providers": {"any.key": {"command": null, "paseoTools": {}}}})
        );
    }

    #[test]
    fn ports_and_provider_refinements_match_source() {
        let value = normalize_persisted(json!({
            "worktrees": {"servicePorts": {"range": " 00001-65535 ", "portScript": " script "}},
        }))
        .unwrap();
        assert_eq!(
            value["worktrees"]["servicePorts"],
            json!({"range": "00001-65535", "portScript": "script"})
        );
        for range in ["0-1", "2-1", "1-65536", "1 -2", "000001-2"] {
            assert!(
                normalize_persisted(json!({"worktrees": {"servicePorts": {"range": range}}}))
                    .is_err()
            );
        }
        assert!(normalize_persisted(json!({"worktrees": {"servicePorts": {}}})).is_err());
        assert!(
            normalize_persisted(
                json!({"agents": {"providers": {"custom": {"extends": "acp", "label": "Custom"}}}})
            )
            .is_err()
        );
        assert!(
            normalize_persisted(json!({"agents": {"providers": {"custom": {"extends": "pi"}}}}))
                .is_err()
        );
        assert!(normalize_persisted(json!({"agents": {"providers": {"custom": {"extends": "custom", "label": "Custom"}}}})).is_err());
        assert!(
            normalize_persisted(json!({"agents": {"providers": {"custom": {"enabled": false}}}}))
                .is_ok()
        );
    }

    #[test]
    fn patch_metadata_default_and_internal_skill_selection() {
        assert_eq!(
            normalize_patch(json!({"metadataGeneration": {}})).unwrap(),
            json!({"metadataGeneration": {"providers": []}})
        );
        assert_eq!(normalize_patch(json!({})).unwrap(), json!({}));
        assert!(normalize_patch(json!({"skills": null})).is_err());
        assert!(
            normalize_patch(json!({"skills": {"selection": {"mode": "all", "skills": []}}}))
                .is_err()
        );
        assert_eq!(
            normalize_patch(json!({"skills": {"selection": {"mode": "custom", "skills": []}}}))
                .unwrap(),
            json!({"skills": {"selection": {"mode": "custom", "skills": []}}})
        );
    }

    /// One stored setting this build does not know or cannot accept does not stop the daemon:
    /// it is left out and named, a profile is dropped from its list, and a provider is turned
    /// off rather than run with defaults its entry replaced.
    #[test]
    fn recovery_leaves_out_what_cannot_be_used_and_names_it() {
        let hash = format!("$2b$12${}", "a".repeat(53));
        let stored = json!({
            "version": 1,
            "daemon": {
                "listen": "127.0.0.1:6767",
                "auth": {"password": hash},
                "tray": "yes",
                "git": {"burst": 2, "maxProcessesPerSecond": 0, "maxProcessConcurrency": 4},
                "appendSystemPrompt": "keep",
                "terminalProfiles": [
                    {"id": "a", "name": "A", "command": "fish"},
                    {"id": "b", "name": "B", "command": "zsh", "args": [1]},
                    {"id": "c", "name": "C"}
                ],
                "relay": {"enabled": false}
            },
            "worktrees": {"servicePorts": {"range": "9-1"}},
            "agents": {
                "providers": {
                    "claude": {"enabled": false},
                    "codex": {"command": []},
                    "wrapped": {"extends": "claude", "label": "Wrapped", "command": ["wrap", 7]},
                    "Bad_Id": {"enabled": true}
                },
                "idleRuntimeTimeoutMs": -1,
                "metadataGeneration": {"providers": [{"provider": "claude"}, {"model": "m"}]},
                "skills": {"selection": {"mode": "some"}}
            },
            "log": {"level": "verbose", "file": {"level": "debug", "path": "daemon.log"}}
        });
        let (value, ignored) = recover_persisted(stored).unwrap();
        assert_eq!(
            value,
            json!({
                "version": 1,
                "daemon": {
                    "listen": "127.0.0.1:6767",
                    "auth": {"password": hash},
                    "git": {"maxProcessConcurrency": 4},
                    "appendSystemPrompt": "keep",
                    "terminalProfiles": [{"id": "a", "name": "A", "command": "fish"}],
                    "relay": {"enabled": false}
                },
                "worktrees": {},
                "agents": {
                    "providers": {
                        "claude": {"enabled": false},
                        "codex": {"enabled": false},
                        "wrapped": {"enabled": false}
                    },
                    "metadataGeneration": {"providers": [{"provider": "claude"}]},
                    "skills": {}
                },
                "log": {"file": {"path": "daemon.log"}}
            })
        );
        assert_eq!(normalize_persisted(value.clone()).unwrap(), value);
        assert_eq!(
            ignored,
            [
                "daemon.tray: Expected boolean",
                "daemon.git.burst: Unrecognized key",
                "daemon.git.maxProcessesPerSecond: Number must be greater than 0",
                "daemon.terminalProfiles.1: args: 0: Expected string",
                "daemon.terminalProfiles.2: command: Required",
                "worktrees.servicePorts.range: Expected an inclusive TCP port range from 1-65535",
                "worktrees.servicePorts: Expected range or portScript",
                "agents.providers.codex: command: Array must contain at least 1 element(s)",
                "agents.providers.wrapped: command: 1: Expected string",
                "agents.providers.Bad_Id: Provider ID \"Bad_Id\" must match /^[a-z][a-z0-9-]*$/.",
                "agents.idleRuntimeTimeoutMs: Number must be greater than or equal to 0",
                "agents.metadataGeneration.providers.1: provider: Required",
                "agents.skills.selection: mode: Expected one of all",
                "log.level: Expected one of trace, debug, info, warn, error, fatal",
                "log.file.level: Unrecognized key",
            ]
        );
        // A configuration that is usable in full is returned as it is, with nothing named.
        assert_eq!(recover_persisted(defaults()).unwrap(), (defaults(), vec![]));
    }

    /// Who can reach the daemon and which code it loads are never guessed from a default.
    #[test]
    fn recovery_fails_closed_on_access_and_plugin_settings() {
        for stored in [
            json!([]),
            json!({"daemon": null}),
            json!({"version": 2}),
            json!({"daemon": {"listen": 6767}}),
            json!({"daemon": {"hostnames": "all"}}),
            json!({"daemon": {"trustedProxies": "loopback"}}),
            json!({"daemon": {"auth": {"password": "not-a-hash"}}}),
            json!({"daemon": {"relay": {"requireProtectedSecurty": true}}}),
            json!({"daemon": {"mcp": {"enabled": "no"}}}),
            json!({"daemon": {"web": {"enabled": 0}}}),
            json!({"daemon": {"cors": {"allowedOrigins": "*"}}}),
            json!({"daemon": {"serviceProxy": {"publicBaseUrl": "relative/path"}}}),
            json!({"pluginsEnabled": "no"}),
            json!({"plugins": {"good-id": {"source": "directory", "path": ""}}}),
            json!({"pluginRegistries": {"main": {}}}),
        ] {
            assert!(recover_persisted(stored.clone()).is_err(), "{stored}");
        }
        // The section that holds such a setting is not left out to get past it.
        let error = recover_persisted(json!({"daemon": {"tray": 1, "listen": 6767}})).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "Invalid persisted config: daemon: listen: Expected string"
        );
    }

    #[test]
    fn plugin_auth_and_nested_provider_constraints() {
        let hash = format!("$2b$12${}", "a".repeat(53));
        let value = normalize_persisted(json!({"daemon": {"auth": {"password": hash}}})).unwrap();
        assert_eq!(value["daemon"]["auth"]["password"], hash);
        assert!(
            normalize_persisted(json!({"daemon": {"auth": {"password": "secret-not-a-hash"}}}))
                .is_err()
        );
        assert!(
            normalize_persisted(
                json!({"daemon": {"serviceProxy": {"publicBaseUrl": "relative/path"}}})
            )
            .is_err()
        );
        assert!(
            normalize_persisted(
                json!({"plugins": {"bad.id": {"source": "directory", "path": "/tmp"}}})
            )
            .is_err()
        );
        assert!(
            normalize_persisted(
                json!({"plugins": {"good-id": {"source": "directory", "path": ""}}})
            )
            .is_err()
        );
        assert!(normalize_persisted(json!({"plugins": {"good-id": {"source": "directory", "path": "/tmp", "unknown": true}}})).is_err());
        let provider = normalize_provider(json!({
            "env": {"TOKEN": "secret"}, "options": {"nullable": null, "disabled": false},
            "models": [{"id": "m", "label": "Model", "extra": true,
                "thinkingOptions": [{"id": "", "label": "", "isDefault": false, "extra": true}]}]
        }))
        .unwrap();
        assert_eq!(
            provider,
            json!({
                "env": {"TOKEN": "secret"}, "options": {"nullable": null, "disabled": false},
                "models": [{"id": "m", "label": "Model",
                    "thinkingOptions": [{"id": "", "label": "", "isDefault": false}]}]
            })
        );
        assert!(normalize_provider(json!({"env": {"TOKEN": null}})).is_err());
        assert!(
            normalize_persisted(json!({"agents": {"catalogRefreshTimeoutMs": 2147483648_u64}}))
                .is_err()
        );
    }
}
