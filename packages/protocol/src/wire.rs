//! Lossless message objects validated against the complete native JSON Schemas.
//! Validation is separate from normalization: unknown extension fields survive.
use crate::{MAX_WEBSOCKET_MESSAGE_BYTES, ProtocolError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::{LazyLock, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Inbound,
    Outbound,
}

pub const SESSION_INBOUND_SCHEMA: &str = include_str!("../schema/session-inbound.json");
pub const SESSION_OUTBOUND_SCHEMA: &str = include_str!("../schema/session-outbound.json");
pub const WS_INBOUND_SCHEMA: &str = include_str!("../schema/ws-inbound.json");
pub const WS_OUTBOUND_SCHEMA: &str = include_str!("../schema/ws-outbound.json");
pub const TERMINAL_STATE_SCHEMA: &str = include_str!("../schema/terminal-state.json");
pub const PASEO_CONFIG_SCHEMA: &str = include_str!("paseo.config.v1.json");

fn compile(schema: &Value) -> jsonschema::Validator {
    jsonschema::options()
        .should_validate_formats(true)
        .should_ignore_unknown_formats(true)
        .offline()
        .build(schema)
        .expect("embedded protocol schema must be valid")
}
struct SchemaEntry {
    tag: &'static str,
    schema: Option<&'static str>,
    validator: OnceLock<jsonschema::Validator>,
}

impl SchemaEntry {
    const fn new(tag: &'static str, schema: Option<&'static str>) -> Self {
        Self {
            tag,
            schema,
            validator: OnceLock::new(),
        }
    }

    fn validate(&self, value: &Value) -> Result<(), ProtocolError> {
        let Some(schema) = self.schema else {
            return Ok(()); // Dispatch checked the complete schema for this entry.
        };
        self.validator
            .get_or_init(|| compile(&serde_json::from_str(schema).expect("embedded protocol JSON")))
            .validate(value)
            .map_err(|e| ProtocolError::Schema(e.instance_path().to_string()))
    }
}

// Sorted, disjoint branches of the checked-in schemas; no runtime schema discovery.
include!(concat!(env!("OUT_DIR"), "/schema_catalogs.rs"));

fn session_catalog(direction: Direction) -> &'static [SchemaEntry] {
    match direction {
        Direction::Inbound => &INBOUND,
        Direction::Outbound => &OUTBOUND,
    }
}

static TERMINAL: LazyLock<jsonschema::Validator> =
    LazyLock::new(|| compile(&serde_json::from_str(TERMINAL_STATE_SCHEMA).unwrap()));
static CONFIG: LazyLock<jsonschema::Validator> =
    LazyLock::new(|| compile(&serde_json::from_str(PASEO_CONFIG_SCHEMA).unwrap()));

fn validate_structure(catalog: &[SchemaEntry], value: &Value) -> Result<(), ProtocolError> {
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .ok_or(ProtocolError::Invalid("type"))?;
    let index = catalog
        .binary_search_by(|entry| entry.tag.cmp(kind))
        .map_err(|_| ProtocolError::UnknownMessage)?;
    catalog[index].validate(value)
}
pub fn validate_session(value: &Value, direction: Direction) -> Result<(), ProtocolError> {
    validate_structure(session_catalog(direction), value)?;
    validate_semantics(value)
}
pub fn validate_terminal_snapshot(value: &Value) -> Result<(), ProtocolError> {
    TERMINAL
        .validate(value)
        .map_err(|e| ProtocolError::Schema(e.instance_path().to_string()))
}
/// Validates the public configuration document without loading filesystem state.
pub fn validate_config(value: &Value) -> Result<(), ProtocolError> {
    CONFIG
        .validate(value)
        .map_err(|e| ProtocolError::Schema(e.instance_path().to_string()))
}
pub fn message_types(direction: Direction) -> impl Iterator<Item = &'static str> {
    session_catalog(direction).iter().map(|entry| entry.tag)
}

/// Every session RPC/event is representable without guessing an incomplete enum.
/// Construct with `parse` for schema validation, or `new` for a future extension.
/// Serde deserialization checks only the structural discriminator because the
/// transport direction is not available to a Deserializer. At network boundaries
/// use `parse_envelope` or `SessionMessage::parse`, not `serde_json::from_slice`.
/// Parsing is lossless: schema defaults and UI-only normalization are not applied.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(transparent)]
pub struct SessionMessage(Map<String, Value>);
impl SessionMessage {
    pub fn new(
        kind: impl Into<String>,
        mut fields: Map<String, Value>,
    ) -> Result<Self, ProtocolError> {
        let kind = kind.into();
        if kind.is_empty() {
            return Err(ProtocolError::Invalid("type"));
        }
        fields.insert("type".into(), Value::String(kind));
        Ok(Self(fields))
    }
    pub fn parse(value: Value, direction: Direction) -> Result<Self, ProtocolError> {
        validate_session(&value, direction)?;
        match value {
            Value::Object(fields) => Ok(Self(fields)),
            _ => Err(ProtocolError::Invalid("message")),
        }
    }
    pub fn kind(&self) -> &str {
        self.0["type"].as_str().expect("validated type")
    }
    pub fn fields(&self) -> &Map<String, Value> {
        &self.0
    }
    pub fn payload(&self) -> Option<&Value> {
        self.0.get("payload")
    }
    pub fn request_id(&self) -> Option<&str> {
        self.0
            .get("requestId")
            .and_then(Value::as_str)
            .or_else(|| self.payload()?.get("requestId")?.as_str())
    }
    pub fn into_value(self) -> Value {
        Value::Object(self.0)
    }
    pub fn into_envelope(self) -> Envelope {
        Envelope::Session { message: self }
    }
}
impl<'de> Deserialize<'de> for SessionMessage {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let fields = Map::<String, Value>::deserialize(d)?;
        if fields
            .get("type")
            .and_then(Value::as_str)
            .is_none_or(|s| s.is_empty())
        {
            return Err(serde::de::Error::custom("message type is required"));
        }
        Ok(Self(fields))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Envelope {
    #[serde(rename = "ping")]
    Ping,
    #[serde(rename = "pong")]
    Pong,
    #[serde(rename = "session")]
    Session { message: SessionMessage },
    #[serde(rename = "hello")]
    Hello(Hello),
    #[serde(rename = "recording_state")]
    RecordingState {
        #[serde(rename = "isRecording")]
        is_recording: bool,
    },
    #[serde(rename = "hello.rejected")]
    HelloRejected {
        reason: String,
        accepts: Vec<String>,
    },
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    pub client_id: String,
    pub client_type: ClientType,
    pub protocol_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Authentication>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_permissions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<ProducerIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Map<String, Value>>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProducerIdentity {
    pub server_id: String,
    pub source_id: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientType {
    Mobile,
    Browser,
    Cli,
    Mcp,
    Hub,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Authentication {
    Password { password: String },
    LocalCredential { token: String },
}
impl std::fmt::Debug for Authentication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Authentication([redacted])")
    }
}
fn validate_envelope(value: &Value, direction: Direction) -> Result<(), ProtocolError> {
    let catalog: &[SchemaEntry] = match direction {
        Direction::Inbound => &WS_IN,
        Direction::Outbound => &WS_OUT,
    };
    validate_structure(catalog, value)?;
    if let Some(message) = value.get("message") {
        if value["type"] == "session" {
            // build.rs verifies this is the wrapper's exact nested oneOf.
            validate_structure(session_catalog(direction), message)
                .map_err(|_| ProtocolError::Schema("/message".into()))?;
        }
        validate_semantics(message)?;
    }
    Ok(())
}

pub fn parse_envelope(bytes: &[u8], direction: Direction) -> Result<Envelope, ProtocolError> {
    if bytes.len() > MAX_WEBSOCKET_MESSAGE_BYTES {
        return Err(ProtocolError::WireLimit);
    }
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ProtocolError::Json)?;
    validate_envelope(&value, direction)?;
    serde_json::from_value(value).map_err(|_| ProtocolError::Json)
}
pub fn encode_envelope(
    envelope: &Envelope,
    direction: Direction,
) -> Result<Vec<u8>, ProtocolError> {
    let value = serde_json::to_value(envelope).map_err(|_| ProtocolError::Json)?;
    validate_envelope(&value, direction)?;
    let bytes = serde_json::to_vec(&value).map_err(|_| ProtocolError::Json)?;
    if bytes.len() > MAX_WEBSOCKET_MESSAGE_BYTES {
        return Err(ProtocolError::WireLimit);
    }
    Ok(bytes)
}

// Cross-field semantics not expressible by the original structural schema.
fn validate_semantics(value: &Value) -> Result<(), ProtocolError> {
    let kind = value["type"].as_str();
    let pin = match kind {
        Some("desktop.app.update.submit.request") => Some(&value["expectedRelease"]),
        Some("desktop.app.update.check.response") => {
            let check = &value["payload"]["check"];
            if check["updateAvailable"] == true
                && (check["supported"] != true || !check["latest"].is_object())
            {
                return Err(ProtocolError::Invalid("desktop app release availability"));
            }
            Some(&check["latest"])
        }
        Some("desktop.app.update.submit.response" | "desktop.app.update.status.response") => {
            let operation = &value["payload"]["operation"];
            let outcome = match operation["phase"].as_str() {
                Some("committed") => Some("committed"),
                Some("failed") => Some("failed"),
                Some("rolledBack") => Some("rolled_back"),
                _ => None,
            };
            if operation["terminal"].as_bool() != Some(outcome.is_some())
                || operation["outcome"].as_str() != outcome
            {
                return Err(ProtocolError::Invalid("desktop app operation outcome"));
            }
            if kind == Some("desktop.app.update.submit.response")
                && !operation["selectedComponents"].is_array()
            {
                return Err(ProtocolError::Invalid("desktop app selected components"));
            }
            Some(&operation["expectedRelease"])
        }
        _ => None,
    };
    if let Some(version) = pin.and_then(|pin| pin["version"].as_str()) {
        crate::components::validate_version(version)
            .map_err(|_| ProtocolError::Invalid("desktop app release version"))?;
    }
    if kind.is_some_and(|kind| kind.starts_with("hub.")) {
        let payload = &value["payload"];
        if let (Some(agent_id), Some(nested_id)) =
            (payload["agentId"].as_str(), payload["agent"]["id"].as_str())
            && agent_id != nested_id
        {
            return Err(ProtocolError::Invalid("hub agent correlation"));
        }
    }
    if kind == Some("browser.automation.execute.request") {
        let command = value.get("command").unwrap_or(value);
        let args = command.get("args").or_else(|| value.get("args"));
        if let Some(args) = args {
            if command["command"] == "wait" {
                let count = ["text", "url"]
                    .iter()
                    .filter(|key| args[**key].as_str().is_some_and(|s| !s.is_empty()))
                    .count();
                if count != 1 {
                    return Err(ProtocolError::Invalid("wait condition"));
                }
            }
            if matches!(command["command"].as_str(), Some("new_tab" | "navigate"))
                && let Some(raw) = args["url"].as_str()
            {
                let url =
                    url::Url::parse(raw).map_err(|_| ProtocolError::Invalid("browser URL"))?;
                if !matches!(url.scheme(), "http" | "https") {
                    return Err(ProtocolError::Invalid("browser URL"));
                }
            }
        }
    }
    Ok(())
}
