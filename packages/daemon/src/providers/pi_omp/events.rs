//! Stateful projection of Pi/OMP RPC frames into the provider-neutral event wire format.
macro_rules! cached_regex {
    ($pattern:literal) => {{
        static REGEX: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new($pattern).expect("static provider pattern")
        });
        &*REGEX
    }};
}
mod ask_form;
mod extensions;
mod notices;
mod permissions;
mod stream;
mod tools;

pub use notices::custom_item;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use tools::tool_item;
use uuid::Uuid;

pub(crate) const OMP_USER_PREFIX: &str = "omp:user:";

/// OMP stamps RPC frames with a stream id, not the journal entry id required
/// by `branch`. The native user timestamp and content survive both projections.
/// A rewind resolves this key to exactly one entry on the current branch.
pub(super) fn omp_user_locator(message: &Value) -> Option<String> {
    if message["role"] != "user" {
        return None;
    }
    let timestamp = message["timestamp"].as_u64()?;
    let digest = omp_user_digest(&message["content"])?;
    Some(format!("{OMP_USER_PREFIX}{timestamp}:{digest}"))
}

pub(crate) fn omp_user_digest(content: &Value) -> Option<String> {
    let mut digest = Sha256::new();
    let mut text = |s: &str| {
        digest.update((s.len() as u64).to_be_bytes());
        digest.update(s);
    };
    if let Some(s) = content.as_str() {
        text("text");
        text(s);
    } else {
        for block in content.as_array()? {
            let kind = block["type"].as_str()?;
            text(kind);
            match kind {
                "text" => text(block["text"].as_str()?),
                "image" => text(&image_digest(block["data"].as_str()?)?),
                _ => return None,
            }
        }
    }
    Some(hex::encode(digest.finalize()))
}

// The live frame carries base64; OMP may persist only the decoded blob's hash.
fn image_digest(data: &str) -> Option<String> {
    use base64::{engine::general_purpose::STANDARD, read::DecoderReader};
    use std::io::Read;

    if let Some(hash) = data.strip_prefix("blob:sha256:") {
        return (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase());
    }
    let mut reader = DecoderReader::new(data.as_bytes(), &STANDARD);
    let mut digest = Sha256::new();
    let mut buffer = [0; 8192];
    loop {
        let n = reader.read(&mut buffer).ok()?;
        if n == 0 {
            return Some(hex::encode(digest.finalize()));
        }
        digest.update(&buffer[..n]);
    }
}

fn omp_user_text(message: &Value) -> String {
    let content = &message["content"];
    let text = tools::content_text(content);
    if text.is_empty() && array(content).iter().any(|part| part["type"] == "image") {
        "[Image]".into()
    } else {
        text
    }
}

struct ToolCall<'a> {
    id: &'a str,
    name: &'a str,
    args: &'a Value,
}

pub(super) fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}
fn string(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}
fn first<'a>(values: &[&'a Value]) -> Option<&'a str> {
    values
        .iter()
        .find_map(|v| v.as_str().filter(|s| !s.trim().is_empty()))
}
fn put(v: &mut Value, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        v[key] = json!(value);
    }
}

/// OMP returns a spill id directly over RPC and nests it in journal entries.
pub(super) fn bash_output(result: &Value) -> Value {
    let Some(id) = first(&[
        &result["artifactId"],
        &result["meta"]["truncation"]["artifactId"],
    ]) else {
        return result["output"].clone();
    };
    let mut output = string(&result["output"]).to_owned();
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output.push_str("[Full output: local://");
    output.push_str(id);
    output.push_str(".log]");
    Value::String(output)
}

pub(super) fn command_output(frame: &Value) -> String {
    let ansi = cached_regex!(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\))");
    ansi.replace_all(string(&frame["text"]), "")
        .trim()
        .to_owned()
}

/// Mixed blocking/background calls contain both arrays. A blocking result
/// owns its child's outcome and label; progress can supply a missing label.
pub(super) fn omp_task_rows(details: &Value) -> impl Iterator<Item = (&Value, bool, Option<&str>)> {
    let results = array(&details["results"]);
    let progress = array(&details["progress"]);
    let finished = results.iter().map(move |row| {
        let label = first(&[&row["description"]]).or_else(|| {
            let snapshot = progress
                .iter()
                .find(|p| p["id"] == row["id"] && p["index"] == row["index"])?;
            first(&[&snapshot["description"]])
        });
        (row, true, label)
    });
    finished.chain(
        progress
            .iter()
            .filter(move |row| !results.iter().any(|result| result["id"] == row["id"]))
            .map(|row| (row, false, first(&[&row["description"]]))),
    )
}

pub(super) fn omp_task_status(row: &Value, terminal: bool) -> &'static str {
    if row["aborted"] == true
        || matches!(
            string(&row["status"]),
            "aborted" | "cancelled" | "canceled" | "stopped"
        )
    {
        "canceled"
    } else if row["error"].as_str().is_some_and(|s| !s.is_empty())
        || row["error"] == true
        || row["exitCode"].as_f64().is_some_and(|n| n != 0.0)
        || matches!(string(&row["status"]), "failed" | "error")
    {
        "failed"
    } else {
        match string(&row["status"]) {
            "completed" => "completed",
            "pending" | "running" | "queued" => "running",
            _ if terminal => "completed",
            _ => "running",
        }
    }
}

/// Native delivery metadata, never task-result markup quoted in arbitrary text.
pub(super) fn omp_task_completions(message: &Value) -> impl Iterator<Item = (&str, &'static str)> {
    let jobs = if (message["role"] == "custom" && message["customType"] == "async-result")
        || (message["role"] == "toolResult" && message["toolName"] == "wait")
    {
        array(&message["details"]["jobs"])
    } else {
        &[]
    };
    jobs.iter().filter_map(|job| {
        if job["type"] != "task"
            || !matches!(
                string(&job["status"]),
                "completed" | "failed" | "error" | "aborted" | "cancelled" | "canceled" | "stopped"
            )
        {
            return None;
        }
        Some((
            first(&[&job["agentId"], &job["jobId"], &job["id"]])?,
            omp_task_status(job, true),
        ))
    })
}

/// Job IDs outlive a turn; the next turn can reuse the call ID. Keep the
/// original request, not the stream of cumulative output snapshots.
struct BackgroundTool {
    name: String,
    args: Value,
    call_id: String,
    turn: Option<String>,
}

impl BackgroundTool {
    fn matches(&self, frame: &Value) -> bool {
        frame["toolCallId"] == self.call_id && frame["toolName"] == self.name
    }

    fn event(&self, mapper: &Mapper, result: &Value, status: &str) -> Value {
        let error = if status == "failed" {
            Value::String(tools::failure(&self.name, result))
        } else {
            Value::Null
        };
        let item = tool_item(
            mapper,
            &self.call_id,
            &self.name,
            &self.args,
            status,
            result,
            &error,
        );
        let mut event = json!({"type":"timeline","provider":mapper.provider});
        event["item"] = item;
        put(&mut event, "turnId", self.turn.as_deref());
        event
    }
}

// agent_end may omit messages. Keep the outcome, not the entire last
// response and its tool arguments, while the tools run.
enum AssistantOutcome {
    Completed,
    Interrupted,
    Failed(String),
}

impl AssistantOutcome {
    fn from_message(family: &str, message: &Value) -> Self {
        if family == "omp" && string(&message["stopReason"]).eq_ignore_ascii_case("aborted") {
            Self::Interrupted
        } else if first(&[&message["errorMessage"]]).is_some()
            || (family == "omp" && message["stopReason"] == "error")
        {
            Self::Failed(terminal_error(family, message))
        } else {
            Self::Completed
        }
    }
}

pub struct Mapper {
    family: String,
    provider: String,
    turn: Option<String>,
    started: bool,
    turn_started: bool,
    assistant: Option<String>,
    tools: HashMap<String, (String, Value)>,
    background_tools: HashMap<String, BackgroundTool>,
    early_job_results: HashMap<String, (&'static str, Value)>,
    permissions: permissions::Permissions,
    extensions: extensions::Extensions,
    /// Effective descriptor patches last sent on this runtime's event stream.
    subagent_descriptors: HashMap<String, serde_json::Map<String, Value>>,
    settled: Vec<Value>,
    terminal: Option<AssistantOutcome>,
    /// OMP can stop before a follow-up model call, leaving a successful
    /// tool call as the last assistant message instead of a provider error.
    cost_refusal: Option<String>,
    usage: Option<Value>,
    assistant_index: usize,
    custom_index: usize,
    users: HashSet<String>,
    clients: VecDeque<(String, Option<String>)>,
    awaiting_prompt_echo: bool,
    child_mappers: HashMap<String, Box<Mapper>>,
    pub(super) eval_images: Option<super::eval_images::Images>,
    bridged: HashMap<String, Value>,
    /// Output of a prompt that has not started the agent, held until that is
    /// certain: the text shown as the command's reply, and for an extension
    /// message the row it keeps when the agent starts after all.
    no_turn_output: Vec<(String, Option<Value>)>,
    stream_text: String,
    stream_thinking: String,
    omp_streams: stream::Streams,
    suppress_next_start: bool,
    card_updates: HashMap<String, (std::time::Instant, bool)>,
    /// Child transcripts: messages are identified by their own timestamp, which a
    /// live child event and the child's file record carry alike, never by a
    /// counter that depends on where reading started.
    native_ids: bool,
    /// Trigger of the manual compaction OMP started last: its end event omits the mode.
    manual_compaction: &'static str,
    /// Transcript replay: a compaction entry came last, and the idle marker OMP writes
    /// right after it would repeat its divider.
    pub(super) compaction_replayed: bool,
}
impl Mapper {
    pub fn new(family: &str, provider: &str) -> Self {
        Self {
            family: family.into(),
            provider: provider.into(),
            turn: None,
            started: false,
            turn_started: false,
            assistant: None,
            tools: HashMap::new(),
            background_tools: HashMap::new(),
            early_job_results: HashMap::new(),
            permissions: permissions::Permissions::default(),
            extensions: extensions::Extensions::default(),
            subagent_descriptors: HashMap::new(),
            settled: Vec::new(),
            terminal: None,
            cost_refusal: None,
            usage: None,
            assistant_index: 0,
            custom_index: 0,
            users: HashSet::new(),
            clients: VecDeque::new(),
            awaiting_prompt_echo: false,
            child_mappers: HashMap::new(),
            eval_images: None,
            bridged: HashMap::new(),
            no_turn_output: Vec::new(),
            stream_text: String::new(),
            stream_thinking: String::new(),
            omp_streams: stream::Streams::default(),
            card_updates: HashMap::new(),
            suppress_next_start: false,
            native_ids: false,
            manual_compaction: "manual",
            compaction_replayed: false,
        }
    }
    /// For child transcripts, read live or from their file.
    pub fn native_ids(mut self) -> Self {
        self.native_ids = true;
        self
    }
    fn native_key(&self, message: &Value, kind: &str) -> Option<String> {
        if !self.native_ids {
            return None;
        }
        let stamp = &message["timestamp"];
        let stamp = stamp
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| stamp.is_number().then(|| stamp.to_string()))?;
        Some(format!("{kind}-{stamp}"))
    }
    pub(super) fn reset_streams(&mut self) {
        self.omp_streams.clear();
    }
    pub fn begin_turn(&mut self, turn_id: &str) {
        self.turn = Some(turn_id.into());
        self.awaiting_prompt_echo = true;
        self.started = false;
        self.turn_started = false;
        self.suppress_next_start = false;
        self.assistant = None;
        self.settled.clear();
        self.terminal = None;
        self.cost_refusal = None;
        self.no_turn_output.clear();
        self.stream_text.clear();
        self.stream_thinking.clear();
        self.reset_streams();
    }
    pub fn announce_turn(&mut self) -> Value {
        self.suppress_next_start = true;
        self.event("turn_started")
    }
    pub fn active_turn_id(&self) -> Option<&str> {
        self.turn.as_deref()
    }
    pub fn end_turn(&mut self) {
        self.turn = None;
        self.started = false;
        self.turn_started = false;
        self.suppress_next_start = false;
        self.assistant = None;
        self.settled.clear();
        self.terminal = None;
        self.cost_refusal = None;
        self.tools.clear();
        self.early_job_results.clear();
        self.clients.clear();
        self.awaiting_prompt_echo = false;
        self.no_turn_output.clear();
        self.stream_text.clear();
        self.stream_thinking.clear();
        self.reset_streams();
        self.card_updates.clear();
    }
    pub fn pending_permissions(&self) -> Vec<Value> {
        self.permissions.pending()
    }
    pub fn has_pending_permissions(&self) -> bool {
        self.permissions.has_pending()
    }
    pub fn permission_response(&mut self, id: &str, response: &Value) -> anyhow::Result<Value> {
        self.permissions.respond(id, response)
    }
    pub fn drain_responses(&mut self) -> Vec<Value> {
        self.permissions.drain()
    }
    pub fn drain_child_sessions(&mut self) -> Vec<Value> {
        self.extensions.drain_children()
    }
    pub fn has_pending_poll(&self) -> bool {
        self.extensions.has_pending_poll() || self.card_updates.values().any(|(_, dirty)| *dirty)
    }

    pub fn poll(&mut self) -> Vec<Value> {
        let events = self.extensions.poll();
        let mut out = self.subagents(events);
        let due: Vec<String> = self
            .card_updates
            .iter_mut()
            .filter_map(|(id, (last, dirty))| {
                if *dirty && last.elapsed() >= std::time::Duration::from_millis(500) {
                    *dirty = false;
                    *last = std::time::Instant::now();
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect();
        for id in due {
            if let Some((name, args)) = self.tools.get(&id).cloned() {
                out.extend(self.tool_events(
                    ToolCall {
                        id: &id,
                        name: &name,
                        args: &args,
                    },
                    "running",
                    &Value::Null,
                    &Value::Null,
                    false,
                ));
            }
        }
        out
    }
    pub fn queue_client_message(&mut self, text: &str, client_message_id: Option<&str>) {
        self.clients
            .push_back((text.into(), client_message_id.map(str::to_owned)));
    }
    pub fn forget_client_message(&mut self, text: &str, client_message_id: Option<&str>) {
        if let Some(index) = self.clients.iter().rposition(|(queued_text, queued_id)| {
            queued_text == text && queued_id.as_deref() == client_message_id
        }) {
            self.clients.remove(index);
        }
    }
    /// Native steers can be delivered ahead of follow-ups, removed or
    /// diverted by an extension. Only the initial prompt has a fixed position.
    fn take_omp_client(&mut self, text: &str) -> Option<(String, Option<String>)> {
        if std::mem::take(&mut self.awaiting_prompt_echo) {
            return self.clients.pop_front();
        }
        self.take_omp_queued_client(text)
    }

    fn take_omp_queued_client(&mut self, text: &str) -> Option<(String, Option<String>)> {
        let skip = usize::from(self.awaiting_prompt_echo);
        let index = self
            .clients
            .iter()
            .enumerate()
            .skip(skip)
            .find_map(|(index, (sent, _))| (sent == text).then_some(index))?;
        self.clients.remove(index)
    }

    pub(super) fn remove_omp_steer(&mut self, text: &str) {
        self.take_omp_queued_client(text);
    }

    /// OMP's user messages accepted but not yet read (`queue_update`): steering, then
    /// follow-ups, each with the client message it was sent as when its text matches one.
    fn queue(&self, frame: &Value) -> Value {
        let mut matched = vec![false; self.clients.len()];
        let messages: Vec<Value> = array(&frame["steering"])
            .iter()
            .chain(array(&frame["followUp"]))
            .filter_map(Value::as_str)
            .map(|text| {
                let mut message = json!({ "text": text });
                let client = self
                    .clients
                    .iter()
                    .enumerate()
                    .skip(usize::from(self.awaiting_prompt_echo))
                    .find_map(|(index, (sent, _))| {
                        (!matched[index] && sent == text).then_some(index)
                    });
                if let Some(index) = client {
                    matched[index] = true;
                    put(
                        &mut message,
                        "clientMessageId",
                        self.clients[index].1.as_deref(),
                    );
                }
                message
            })
            .collect();
        json!({"type":"provider_queue_changed","provider":self.provider,"messages":messages})
    }
    /// The agent's working directory, which `ask` form image paths are relative to.
    pub fn set_cwd(&mut self, cwd: &str) {
        self.permissions.set_cwd(cwd);
    }
    pub fn set_bridged_tools(&mut self, tools: &Value) {
        self.bridged.clear();
        for pair in array(tools) {
            if let Some(name) = pair[0].as_str() {
                self.bridged.insert(name.into(), pair[1].clone());
            }
        }
    }
    pub fn submitted_user_entry(&mut self, entry: &Value) -> Vec<Value> {
        let (Some(id), Some(text)) = (first(&[&entry["id"]]), entry["text"].as_str()) else {
            return Vec::new();
        };
        let client = self
            .clients
            .iter()
            .position(|(t, _)| t == text)
            .and_then(|i| self.clients.remove(i))
            .or_else(|| self.clients.pop_front())
            .and_then(|(_, id)| id);
        let mut item = json!({"type":"user_message","text":text,"messageId":id.trim()});
        put(&mut item, "clientMessageId", client.as_deref());
        vec![self.timeline(item)]
    }
    fn delta(&mut self, message: &Value, thinking: bool, text: &str) -> Value {
        if thinking {
            self.stream_thinking.push_str(text);
            self.timeline(json!({"type":"reasoning","text":text}))
        } else {
            self.stream_text.push_str(text);
            let id = self
                .assistant
                .get_or_insert_with(|| {
                    first(&[&message["responseId"]])
                        .map(str::to_owned)
                        .unwrap_or_else(|| Uuid::new_v4().to_string())
                })
                .clone();
            self.timeline(json!({"type":"assistant_message","text":text,"messageId":id}))
        }
    }
    fn cumulative(&mut self, message: &Value) -> Vec<Value> {
        let mut text = String::new();
        let mut thinking = String::new();
        for block in array(&message["content"]) {
            match string(&block["type"]) {
                "text" => text.push_str(string(&block["text"])),
                "thinking" => thinking.push_str(string(&block["thinking"])),
                _ => {}
            }
        }
        let mut out = Vec::new();
        if let Some(suffix) = thinking
            .strip_prefix(self.stream_thinking.as_str())
            .filter(|s| !s.is_empty())
        {
            out.push(self.delta(message, true, suffix));
        }
        if let Some(suffix) = text
            .strip_prefix(self.stream_text.as_str())
            .filter(|s| !s.is_empty())
        {
            out.push(self.delta(message, false, suffix));
        }
        out
    }
    fn event(&self, kind: &str) -> Value {
        let mut v = json!({"type":kind,"provider":self.provider});
        put(&mut v, "turnId", self.turn.as_deref());
        v
    }
    fn timeline(&self, item: Value) -> Value {
        let mut v = self.event("timeline");
        v["item"] = item;
        v
    }
    /// The agent started: command text is dropped, extension messages keep
    /// their own rows.
    fn take_no_turn_rows(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.no_turn_output)
            .into_iter()
            .filter_map(|(_, row)| row)
            .map(|row| self.timeline(row))
            .collect()
    }
    pub(super) fn undispatched_requests(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        for (id, request) in self.omp_streams.undispatched() {
            let call = ToolCall {
                id: &id,
                name: &request.name,
                args: &request.args,
            };
            let mut events = self.tool_events(call, "canceled", &Value::Null, &Value::Null, false);
            if let Some(event) = events
                .iter_mut()
                .find(|event| event["item"]["type"] == "tool_call")
            {
                event["item"]["ompRequest"] = request.facts;
            }
            out.extend(events);
        }
        out
    }
    fn stream_events(&self, items: Vec<Value>) -> Vec<Value> {
        items
            .into_iter()
            .map(|mut item| {
                if item["type"] == "omp_authoritative_message" {
                    let mut event = self.event("timeline_reconcile");
                    for key in ["messageId", "items", "diagnostic"] {
                        event[key] = item[key].take();
                    }
                    event
                } else {
                    self.timeline(item)
                }
            })
            .collect()
    }
    fn subagents(&mut self, mut events: Vec<Value>) -> Vec<Value> {
        self.extensions.attach_child_sources(&mut events);
        events
            .into_iter()
            .filter(|event| {
                let id = string(&event["id"]);
                if event["type"] == "remove" {
                    return self.subagent_descriptors.remove(id).is_some();
                }
                let fields = event
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(key, _)| !matches!(key.as_str(), "type" | "id"));
                let Some(state) = self.subagent_descriptors.get_mut(id) else {
                    self.subagent_descriptors.insert(
                        id.into(),
                        fields
                            .map(|(key, value)| (key.clone(), value.clone()))
                            .collect(),
                    );
                    return true;
                };
                let mut changed = false;
                for (key, value) in fields {
                    if state.get(key) == Some(value) {
                        continue;
                    }
                    state.insert(key.clone(), value.clone());
                    changed = true;
                }
                changed
            })
            .map(|event| json!({"type":"provider_subagent","provider":self.provider,"event":event}))
            .collect()
    }
    pub(super) fn has_background_tool(&self, frame: &Value) -> bool {
        if self.family == "omp" && frame["toolName"] == "task" {
            return self.extensions.has_task_update(
                string(&frame["toolCallId"]),
                &frame["partialResult"]["details"],
            );
        }
        self.background_tools
            .get(string(&frame["partialResult"]["details"]["async"]["jobId"]))
            .is_some_and(|tool| tool.matches(frame))
    }

    /// OMP sends the same settled job frame in a live update and a journal
    /// `custom` entry. A fast job can settle just before its call returns.
    pub(super) fn job_result(&mut self, frame: &Value, result: &Value) -> Option<Value> {
        let job = &result["details"]["async"];
        let status = match string(&job["state"]) {
            "running" => "running",
            "completed" => "completed",
            "failed" => "failed",
            "cancelled" => "canceled",
            _ => return None,
        };
        let name = string(&frame["toolName"]);
        if self.family == "omp" && name == "task" && job["type"] == "task" && status != "running" {
            return self
                .extensions
                .task_card_update(first(&[&frame["toolCallId"]])?, &result["details"]);
        }
        if self.family != "omp" || !matches!(name, "bash" | "eval") || !result["content"].is_array()
        {
            return None;
        }
        let id = first(&[&frame["toolCallId"]])?;
        let job_id = first(&[&job["jobId"]])?;
        if let Some(tool) = self.background_tools.get(job_id) {
            if !tool.matches(frame) {
                return None;
            }
            let event = tool.event(self, result, status);
            if status != "running" {
                self.background_tools.remove(job_id);
            }
            return Some(event);
        }
        if status != "running" && self.tools.get(id).is_some_and(|(tool, _)| tool == name) {
            self.early_job_results
                .insert(id.into(), (status, result.clone()));
        }
        None
    }

    fn returned_tool(
        &mut self,
        id: &str,
        (name, args): (String, Value),
        result: &Value,
        failed: bool,
        error: &Value,
        replay: bool,
    ) -> Vec<Value> {
        let job = &result["details"]["async"];
        let status = if failed { "failed" } else { "completed" };
        let early = self.early_job_results.remove(id);
        if self.family == "omp"
            && matches!(name.as_str(), "bash" | "eval")
            && !self.bridged.contains_key(&name)
            && !failed
            && job["state"] == "running"
            && let Some(job_id) = first(&[&job["jobId"]])
        {
            let tool = BackgroundTool {
                name,
                args,
                call_id: id.into(),
                turn: self.turn.clone(),
            };
            if let Some((status, final_result)) = early
                && final_result["details"]["async"]["jobId"] == job_id
            {
                return vec![tool.event(self, &final_result, status)];
            }
            // Returning control to the model isn't a job exit. A historical
            // handoff, on the other hand, cannot establish a live job.
            let events = self.tool_events(
                ToolCall {
                    id,
                    name: &tool.name,
                    args: &tool.args,
                },
                if replay { "completed" } else { "running" },
                result,
                error,
                replay,
            );
            self.background_tools.insert(job_id.into(), tool);
            return events;
        }
        self.tool_events(
            ToolCall {
                id,
                name: &name,
                args: &args,
            },
            status,
            result,
            error,
            replay,
        )
    }

    fn tool_events(
        &mut self,
        call: ToolCall<'_>,
        status: &str,
        result: &Value,
        error: &Value,
        replay: bool,
    ) -> Vec<Value> {
        let ToolCall { id, name, args } = call;
        let mut item = if let Some(identity) = self.bridged.get(name) {
            json!({"type":"tool_call","callId":id,"name":format!("{} / {}",string(&identity["server"]),string(&identity["tool"])),"status":status,"error":if status=="failed"{error.clone()}else{Value::Null},"detail":{"type":"unknown","input":args,"output":result}})
        } else {
            tool_item(self, id, name, args, status, result, error)
        };
        let mut extension_events = Vec::new();
        if self.family == "omp" && name == "task" && !replay {
            extension_events = self.extensions.omp_task(id, result);
        } else if self.family != "omp" {
            extension_events = self.extensions.tool(id, name, args, status, result);
            if let Some(detail) = self.extensions.followup_detail(name, args, result) {
                item["detail"] = detail;
            }
        }
        if self.family == "omp" && !item.is_null() {
            self.extensions.card(id, &mut item["detail"]);
            if let Some(facts) = self.omp_streams.take_tool_request(id) {
                item["ompRequest"] = facts;
            }
            if replay && name == "subagent" {
                let mut targets: Vec<&str> = array(&args["poll"])
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                if !targets.is_empty() && targets.len() == array(&args["poll"]).len() {
                    targets.sort_unstable();
                    item["callId"] = json!(format!("omp-poll:{}", targets.join(",")));
                }
            }
        }
        let mut out = Vec::new();
        if !item.is_null() {
            let mut event = self.timeline(item);
            if self.family == "omp" && name == "task" && status != "running" {
                let details = result
                    .get("details")
                    .filter(|d| !d.is_null())
                    .unwrap_or(&result["content"]["details"]);
                self.extensions.returned_task(&mut event, details, replay);
            }
            out.push(event);
        }
        out.extend(self.subagents(extension_events));
        // Only committed results carry the full list. OMP's todo_reminder omits
        // completed tasks, and replay supplies one snapshot for the active branch.
        if status == "completed"
            && !(replay && self.family == "omp")
            && let Some(todo) = extensions::todo(&self.family, name, result)
        {
            out.push(self.timeline(todo));
        }
        out
    }
    /// OMP compaction markers. Manual ones (`/compact`, a compacting `/handoff`)
    /// also show OMP's reason when they fail or have nothing to compact.
    fn compaction(&mut self, event: &Value) -> Option<Vec<Value>> {
        let kind = string(&event["type"]);
        let (manual, start) = match kind {
            "manual_compaction_start" => (true, true),
            "manual_compaction_end" => (true, false),
            "auto_compaction_start" => (false, true),
            "auto_compaction_end" => (false, false),
            _ => return None,
        };
        if manual && start {
            self.manual_compaction = if event["mode"] == "handoff" {
                "handoff"
            } else {
                "manual"
            };
        }
        let trigger = if manual {
            self.manual_compaction
        } else {
            "auto"
        };
        let reason = event["errorMessage"]
            .as_str()
            .filter(|reason| !reason.is_empty());
        // A skip is benign (nothing to compact, or a fallback to the next method),
        // even when OMP explains it.
        let status = if start {
            "loading"
        } else if event["skipped"] == true {
            "skipped"
        } else if event["aborted"] == true || reason.is_some() {
            "failed"
        } else {
            "completed"
        };
        let mut item = json!({"type":"compaction","status":status,"trigger":trigger});
        if event["result"]["tokensBefore"].is_number() {
            item["preTokens"] = event["result"]["tokensBefore"].clone();
        }
        let mut items = vec![item];
        if manual && let Some(reason) = reason {
            items.push(match status {
                "skipped" => json!({"type":"notification","level":"info","message":reason}),
                _ if event["aborted"] == true => {
                    json!({"type":"notification","level":"warning","message":format!("Compaction stopped: {reason}")})
                }
                _ => json!({"type":"notification","level":"error","message":format!("Compaction failed: {reason}")}),
            });
        }
        Some(items)
    }
    pub fn map(&mut self, frame: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        let kind = string(&frame["type"]);
        match kind{
            "command_output" if self.turn.is_some()=>{
                let text = command_output(frame);
                if !text.is_empty(){if self.started{out.push(self.timeline(json!({"type":"assistant_message","text":text})));}else{self.no_turn_output.push((text,None));}}
            }
            "notice" if self.family == "omp" && frame["source"] == "cost-gate"
                && frame["level"] == "error" && (self.started || self.turn.is_some())
                && frame["message"].is_string() => {
                // The refusal precedes both agent_end and prompt_result. The
                // manager shows the terminal error, so don't post it twice.
                self.cost_refusal = first(&[&frame["message"]]).map(str::to_owned);
            }
            "prompt_result" if self.turn.is_some() && !self.started => {
                // OMP reports agentInvoked even for a cost refusal or abort
                // before dispatch. Neither case has a subsequent agent_end.
                let local = frame["agentInvoked"] == false;
                let status = string(&frame["status"]);
                let ends_turn = local || (self.family == "omp" && matches!(status, "error" | "aborted"));
                if !ends_turn {
                    return out;
                }
                if local && let Some((text, client)) = self.clients.pop_front() {
                    let mut item = json!({"type":"user_message","text":text});
                    put(&mut item, "clientMessageId", client.as_deref());
                    out.push(self.timeline(item));
                }
                for (text, _) in std::mem::take(&mut self.no_turn_output) {
                    out.push(self.timeline(json!({"type":"assistant_message","text":text})));
                }
                let mut event = self.event("turn_completed");
                let error = first(&[&frame["error"]["message"], &frame["error"]]);
                if status == "aborted" {
                    event["type"] = json!("turn_canceled");
                    event["reason"] = json!("interrupted");
                } else if status == "error" || error.is_some() {
                    event["type"] = json!("turn_failed");
                    event["error"] = json!(error.or(self.cost_refusal.as_deref()).unwrap_or("Provider request failed"));
                }
                if event["type"] != "turn_completed" {
                    out.extend(self.cancel_work());
                }
                self.end_turn();
                out.push(event);
            }
            "agent_start"=>{self.started=true;out.extend(self.take_no_turn_rows());if let Some(id)=frame["sessionId"].as_str(){out.push(json!({"type":"thread_started","provider":self.provider,"sessionId":id}));}},
            "turn_end" if self.family == "omp" => out.extend(self.undispatched_requests()),
            "turn_start"=>{
                if self.family == "omp" {
                    out.extend(self.undispatched_requests());
                }
                if self.suppress_next_start {
                    self.suppress_next_start = false;
                } else if self.family == "omp" || !self.turn_started {
                    out.push(self.event("turn_started"));
                }
                self.started = true;
                self.turn_started = true;
                out.extend(self.take_no_turn_rows());
            },
            "thinking_level_changed" => {
                let omp = self.family == "omp";
                let level = if omp { super::thinking_selector(frame) } else { &frame["level"] };
                if level.as_str().is_some_and(|s| super::catalog::valid_thinking(s, omp))
                    || (omp && level.is_null())
                {
                    out.push(json!({"type":"thinking_option_changed","provider":self.provider,"thinkingOptionId":level}));
                }
            }
            "message_start"=>{if frame["message"]["role"]=="assistant"{if self.family=="omp"{self.omp_streams.start(frame);}else{self.assistant=first(&[&frame["message"]["responseId"]]).map(str::to_owned);self.stream_text.clear();self.stream_thinking.clear();}}},
            "message_update"=>{
                if frame.get("message").is_some_and(|m|!m.is_null()&&m["role"]!="assistant"){return out;}
                if self.family == "omp" {
                    let items = self.omp_streams.update(frame);
                    return self.stream_events(items);
                }
                if frame["message"]["role"]=="assistant" && frame["message"]["content"].is_array() {
                    // Snapshots may already include deltas still queued for delivery.
                    out.extend(self.cumulative(&frame["message"]));
                } else {
                    let update=&frame["assistantMessageEvent"];match string(&update["type"]){
                        "text_delta"=>out.push(self.delta(&frame["message"],false,update["delta"].as_str().unwrap_or(""))),
                        "thinking_delta"=>out.push(self.delta(&frame["message"],true,update["delta"].as_str().unwrap_or(""))),_=>{}
                    }
                }
            }
            "message_end"=>{
                let message = &frame["message"];
                if message["role"] == "custom" && self.extensions.interrupted_delivery(message) {
                    return out;
                }
                match string(&message["role"]){
                    "assistant"=>{
                        if self.family == "omp" {
                            let items = self.omp_streams.finish(frame);
                            out.extend(self.stream_events(items));
                        } else {
                            out.extend(self.cumulative(message));
                            self.assistant = None;
                            self.stream_text.clear();
                            self.stream_thinking.clear();
                        }
                        self.terminal = Some(AssistantOutcome::from_message(&self.family, message));
                    },
                    "custom"=>{let changes=if self.family=="omp"{self.extensions.omp_custom(message)}else{self.extensions.custom(message)};out.extend(self.subagents(changes));let id=format!("{}-custom-{}",self.provider,Uuid::new_v4());if let Some(mut item)=custom_item(&self.family,message,&id){if self.family=="omp"&&item["type"]=="user_message"{if let Some((text,client))=self.take_omp_client(string(&item["text"])){item["text"]=json!(text);put(&mut item,"clientMessageId",client.as_deref());}else{return out;}}
                        // What an extension posts while its command runs is that command's reply.
                        if self.turn.is_some()&&!self.started&&item["metadata"]["customType"].is_string()&&item["metadata"]["source"]!="omp_btw_inject"{let text=string(&item["detail"]["text"]).to_owned();self.no_turn_output.push((text,Some(item)));}else{out.push(self.timeline(item));}}},
                    "toolResult" if self.family=="omp"=>{let changes=self.extensions.omp_custom(message);out.extend(self.subagents(changes));},
                    "user" if self.family == "omp" => {
                        let id = first(&[&message["entryId"], &message["id"]]);
                        if id.is_some_and(|id| !self.users.insert(id.into())) {
                            return out;
                        }
                        let text = omp_user_text(message);
                        if !text.is_empty() {
                            let mut item = json!({"type":"user_message","text":text});
                            if let Some(id) = id {
                                item["messageId"] = json!(id);
                            } else if let Some(locator) = omp_user_locator(message) {
                                item["messageId"] = Value::String(locator);
                            }
                            let key = if text == "[Image]" && array(&message["content"]).iter()
                                .all(|part| part["type"] != "text") { "" } else { &text };
                            let sent = if message["steering"] == true {
                                self.take_omp_queued_client(key)
                            } else {
                                self.take_omp_client(key)
                            };
                            if let Some((_, Some(client))) = sent {
                                item["clientMessageId"] = Value::String(client);
                            }
                            out.push(self.timeline(item));
                        }
                    }
                    _ => {}
                }
            }
            "tool_execution_start"=>{let id=string(&frame["toolCallId"]);let name=string(&frame["toolName"]);let args=&frame["args"];self.tools.insert(id.into(),(name.into(),args.clone()));if let Some(req)=self.permissions.start(&self.family,&self.provider,id,name,args){let mut e=self.event("permission_requested");e["request"]=req;out.push(e);}out.extend(self.tool_events(ToolCall { id, name, args },"running",&Value::Null,&Value::Null,false));},
            "tool_execution_update" => {
                let id = string(&frame["toolCallId"]);
                let partial = &frame["partialResult"];
                if self.family == "omp" && matches!(string(&frame["toolName"]), "bash" | "eval")
                    && partial["details"]["async"]["jobId"].is_string()
                {
                    out.extend(self.job_result(frame, partial));
                } else if self.family == "omp" && frame["toolName"] == "task"
                    && self.tools.get(id).is_none_or(|(name, _)| name != "task")
                {
                    // A job snapshot can label or settle known children, never
                    // start them or reopen the spawning call.
                    let details = &partial["details"];
                    if self.extensions.has_task_update(id, details) {
                        out.extend(self.extensions.task_card_update(id, details));
                        let changes = self.extensions.task_updates(id, details);
                        out.extend(self.subagents(changes));
                    }
                } else if let Some((name, args)) = self.tools.get(id).cloned() {
                    out.extend(self.tool_events(ToolCall { id, name: &name, args: &args },
                        "running", partial, &Value::Null, false));
                }
            }
            "tool_execution_end" => {
                let id = string(&frame["toolCallId"]);
                let (name, args) = self.tools.remove(id)
                    .unwrap_or_else(|| (string(&frame["toolName"]).into(), Value::Null));
                self.permissions.finish(id, &name);
                let result = &frame["result"];
                let failed = frame["isError"] == true || (self.family == "omp"
                    && name == "web_search" && result["details"]["error"].is_string());
                let error = if !failed { Value::Null } else if self.family == "omp" {
                    json!(tools::failure(&name, result))
                } else {
                    result.clone()
                };
                let task = name == "task";
                out.extend(self.returned_tool(id, (name, args), result, failed, &error, false));
                if task {
                    self.extensions.finish_card(id);
                    self.card_updates.remove(id);
                }
            }
            "extension_error" if self.family == "omp" => {
                let extension = string(&frame["extensionPath"])
                    .rsplit(['/', '\\'])
                    .find(|part| !part.is_empty())
                    .unwrap_or("unknown");
                let event = first(&[&frame["event"]]).unwrap_or("an event");
                let error = first(&[&frame["error"]]).unwrap_or("Unknown error");
                out.push(self.timeline(json!({"type":"notification","level":"error",
                    "message":format!("OMP extension {extension} failed during {event}: {error}")})));
            }
            "extension_ui_request" if self.family == "omp"
                && frame["method"] == "input" && frame["secret"] == true =>
            {
                // A permission card cannot mask this input or safely relay its resolution.
                self.permissions.cancel_unshown(string(&frame["id"]));
                out.push(self.timeline(json!({"type":"notification","level":"warning",
                    "message":"Passession cannot collect this secret. Enter it in standalone OMP."})));
            }
            "extension_ui_request"=>{
                if frame["method"]=="notify"{let message=string(&frame["message"]);if let Some(changes)=self.extensions.notification(message){out.extend(self.subagents(changes));}else if !["PSESS_ENTRY_CAPTURE ","PSESS_SUBMITTED_USER_ENTRY ","PSESS_COMMAND_RESULT "].iter().any(|prefix|message.strip_prefix(*prefix).and_then(|body|serde_json::from_str::<Value>(body).ok()).is_some_and(|v|v.is_object()))&&!message.is_empty(){out.push(self.timeline(json!({"type":"notification","level":match string(&frame["notifyType"]){"warning"=>"warning","error"=>"error",_=>"info"},"message":message})));}}
                else if self.family == "omp"
                    && matches!(frame["method"].as_str(), Some("setStatus" | "setWidget"))
                {
                    out.extend(super::extension_ui::patch(frame));
                }
                else if self.family == "omp" && frame["method"] == "open_url" && frame["url"].is_string() {
                    let url = string(&frame["url"]);
                    let mut lines = vec![format!("[Open URL]({url})"), format!("URL: {url}")];
                    if let Some(url) = frame["launchUrl"].as_str() {
                        lines.push(format!("Launch URL: {url}"));
                    }
                    if let Some(instructions) = frame["instructions"].as_str() {
                        lines.push(String::new());
                        lines.push(instructions.into());
                    }
                    out.push(self.timeline(json!({"type":"assistant_message","text":lines.join("\n"),"daemonOwned":true})));
                }
                else if frame["method"] == "cancel" {
                    if let Some(id) = self.permissions.cancel(frame) {
                        let mut e = self.event("permission_resolved");
                        e["requestId"] = json!(id);
                        e["resolution"] = json!({"behavior":"deny","message":"Withdrawn by the agent"});
                        out.push(e);
                    }
                }
                else if let Some(request) = self.permissions.dialog(
                    &self.family, &self.provider, self.turn.as_deref(), frame,
                ) {
                    let mut e = self.event("permission_requested");
                    e["request"] = request;
                    out.push(e);
                }
            }
            "compaction_start"|"compaction_end"=>out.push(self.timeline(json!({"type":"compaction","status":if kind.ends_with("start"){"loading"}else{"completed"},"trigger":if frame["reason"]=="manual"{"manual"}else{"auto"}}))),
            "auto_retry_start" if self.family!="omp"=>out.push(self.timeline(json!({"type":"error","message":format!("Provider retry (attempt {}): {}",frame["attempt"],string(&frame["errorMessage"]))}))),
            "session_stats"=>{let stats=&frame["stats"];let number=|v:&Value|if v.is_number(){v.clone()}else{json!(0)};let mut usage=json!({"inputTokens":number(&stats["tokens"]["input"]),"cachedInputTokens":number(&stats["tokens"]["cacheRead"]),"outputTokens":number(&stats["tokens"]["output"]),"totalCostUsd":number(&stats["cost"])});for (from,to) in [("contextWindow","contextWindowMaxTokens"),("tokens","contextWindowUsedTokens")]{if stats["contextUsage"][from].is_number(){usage[to]=stats["contextUsage"][from].clone();}}let nonzero=usage.as_object().unwrap().iter().any(|(k,v)|k.starts_with("contextWindow")||v.as_f64().unwrap_or(0.)!=0.);if nonzero&&self.usage.as_ref()!=Some(&usage){self.usage=Some(usage.clone());let mut e=json!({"type":"usage_updated","provider":self.provider,"usage":usage});if let Some(id)=frame["turnId"].as_str(){e["turnId"]=json!(id);}out.push(e);}},
            "subagent_lifecycle"|"subagent_progress" if self.family=="omp"=>{
                let payload=&frame["payload"];let parent=string(&payload["parentToolCallId"]);let mapped=self.extensions.omp_event(kind,payload);
                if let Some((name,args))=self.tools.get(parent).cloned(){
                    let now=std::time::Instant::now();let emit=if let Some((last,dirty))=self.card_updates.get_mut(parent){if last.elapsed()>=std::time::Duration::from_millis(500){*last=now;*dirty=false;true}else{*dirty=true;false}}else{self.card_updates.insert(parent.into(),(now,false));true};
                    if emit{out.extend(self.tool_events(ToolCall { id: parent, name: &name, args: &args },"running",&Value::Null,&Value::Null,false));}
                }
                if let Some(e)=mapped{
                    out.extend(self.extensions.native_task_label(parent, payload));
                    out.extend(self.subagents(vec![e]));
                }
            },
            "subagent_event" if self.family=="omp"=>{
                let p = &frame["payload"];
                let id = string(&p["id"]);
                if p["event"]["type"] == "message_end" && !self.extensions.omp_stopped(id)
                    && p["parentToolCallId"].as_str().zip(self.omp_owner(id)).is_none_or(|(source, current)| source == current)
                {
                    let child = self.child_mappers.entry(id.into()).or_insert_with(|| {
                        let mut child = Mapper::new("omp",&self.provider).native_ids();
                        child.eval_images = self.eval_images.clone();
                        Box::new(child)
                    });
                    for e in child.replay_message(&p["event"]["message"],None) {
                        if e["type"] == "timeline" {
                            let mut event=json!({"type":"timeline","id":id,"item":e["item"]});
                            if let Some(ts)=e.get("timestamp"){event["timestamp"]=ts.clone();}
                            out.push(json!({"type":"provider_subagent","provider":self.provider,"event":event}));
                        }
                    }
                }
            },
            "queue_update" if self.family=="omp"=>out.push(self.queue(frame)),
            "agent_end"|"agent_settled"=>{
                if self.turn.is_none()&&!(self.family=="omp"&&self.started){return out;}
                if self.family!="omp"&&kind=="agent_end"&&frame.get("willRetry").is_some(){self.settled=array(&frame["messages"]).to_vec();return out;}
                let messages=if kind=="agent_settled"{&self.settled[..]}else{array(&frame["messages"])};
                let last = messages.iter().rev().find(|m| m["role"] == "assistant")
                    .map(|message| AssistantOutcome::from_message(&self.family, message))
                    .or(self.terminal.take());
                if self.family == "omp" && last.is_none() && !self.started {
                    return out;
                }
                let mut e = self.event("turn_completed");
                if let Some(refusal) = self.cost_refusal.take() {
                    e["type"] = json!("turn_failed");
                    e["error"] = Value::String(refusal);
                } else if let Some(AssistantOutcome::Failed(error)) = last {
                    e["type"] = json!("turn_failed");
                    e["error"] = Value::String(error);
                } else if matches!(last, Some(AssistantOutcome::Interrupted)) {
                    e["type"] = json!("turn_canceled");
                    e["reason"] = json!("interrupted");
                }
                if e["type"] == "turn_completed" {
                    out.extend(self.undispatched_requests());
                } else {
                    out.extend(self.cancel_work());
                }
                self.end_turn();
                out.push(e);
            }
            "process_exit"=>{let mut e=self.event("turn_failed");e["sessionEnded"]=json!(true);e["error"]=json!(frame["error"].as_str().unwrap_or("Provider process exited"));out.extend(self.close_work());self.end_turn();out.push(e);},
            _ if self.family == "omp" => {
                // These are OMP-only event types, not modifiers of ordinary RPC frames.
                if let Some(items) = self.compaction(frame) {
                    out.extend(items.into_iter().map(|item| {
                        json!({"type":"timeline","provider":self.provider,"item":item})
                    }));
                } else if let Some(item) = notices::runtime(frame) {
                    out.push(json!({"type":"timeline","provider":self.provider,"item":item}));
                }
            }
            _=>{}
        }
        out
    }
    pub fn cancel_work(&mut self) -> Vec<Value> {
        // The manager withdraws outstanding cards on failure or interruption.
        // An aborted OMP run does not always send a cancel for every dialog.
        if self.family == "omp" && self.turn.is_some() {
            self.permissions.withdraw_all();
        }
        let calls: Vec<_> = self.tools.drain().collect();
        let mut out = self.undispatched_requests();
        for (id, (name, args)) in calls {
            out.extend(self.tool_events(
                ToolCall {
                    id: &id,
                    name: &name,
                    args: &args,
                },
                "canceled",
                &Value::Null,
                &Value::Null,
                false,
            ));
        }
        // Native failure/abort is not an operator Stop. Only settle OMP
        // children after their session-scoped cancellation has been acknowledged.
        if self.family != "omp" {
            let events = self.extensions.cancel();
            out.extend(self.subagents(events));
        }
        out
    }
    pub(super) fn omp_owner(&self, id: &str) -> Option<&str> {
        self.extensions.omp_owner(id)
    }

    pub(super) fn omp_task_calls(&self) -> impl Iterator<Item = &str> {
        self.tools
            .iter()
            .filter(|(_, (name, _))| name == "task")
            .map(|(id, _)| id.as_str())
    }

    pub(super) fn interrupt_omp_child(&mut self, id: &str, owner: &str) -> Vec<Value> {
        let change = self.extensions.interrupt_omp_child(id, owner);
        if self.extensions.omp_stopped(id) {
            self.child_mappers.remove(id);
        }
        self.subagents(change.into_iter().collect())
    }

    pub fn has_running_omp_children(&self) -> bool {
        self.extensions.has_running_omp_children()
    }

    pub fn running_omp_children(&self) -> Vec<String> {
        self.extensions.running_omp_children()
    }
    pub fn settle_missing_omp_children(
        &mut self,
        candidates: &[String],
        active: &HashSet<&str>,
    ) -> Vec<Value> {
        let events = self
            .extensions
            .settle_missing_omp_children(candidates, active);
        let out = self.subagents(events);
        for event in &out {
            if let Some(parent) = event["event"]["id"]
                .as_str()
                .and_then(|id| self.subagent_descriptors.get(id))
                .and_then(|fields| fields.get("toolCallId"))
                .and_then(Value::as_str)
            {
                self.extensions.finish_card(parent);
            }
        }
        out
    }
    pub fn close_work(&mut self) -> Vec<Value> {
        let mut out = self.cancel_work();
        if self.family == "omp" {
            self.permissions.withdraw_all();
            for tool in self.background_tools.values() {
                out.push(tool.event(self, &Value::Null, "canceled"));
            }
            self.background_tools.clear();
            let events = self.extensions.cancel();
            out.extend(self.subagents(events));
        } else {
            let events = self.extensions.poll();
            out.extend(self.subagents(events));
            self.extensions.clear_async_runs();
            let events = self
                .subagent_descriptors
                .iter()
                .filter(|(_, fields)| {
                    fields
                        .get("status")
                        .is_some_and(|status| status == "running")
                })
                .map(|(id, _)| json!({"type":"upsert","id":id,"status":"canceled"}))
                .collect();
            out.extend(self.subagents(events));
        }
        out
    }
    pub fn replay_message(&mut self, message: &Value, message_id: Option<&str>) -> Vec<Value> {
        let mut out = Vec::new();
        match string(&message["role"]) {
            "user" => {
                let text = if self.family == "omp" {
                    omp_user_text(message)
                } else {
                    tools::content_text(&message["content"])
                };
                if !text.is_empty() {
                    let mut item = json!({"type":"user_message","text":text});
                    let native = self
                        .native_key(message, "user")
                        .map(|key| format!("{}-{key}", self.provider));
                    put(&mut item, "messageId", native.as_deref().or(message_id));
                    let mut event = self.timeline(item);
                    if self.family == "omp"
                        && !self.native_ids
                        && message_id.is_some()
                        && let Some(locator) = omp_user_locator(message)
                    {
                        event["providerMessageId"] = Value::String(locator);
                    }
                    out.push(event);
                }
            }
            "assistant" => {
                self.assistant_index += 1;
                let id = first(&[&message["responseId"]])
                    .map(str::to_owned)
                    .or_else(|| {
                        self.native_key(message, "assistant")
                            .map(|key| format!("{}-{key}", self.provider))
                    })
                    .or_else(|| message_id.map(str::to_owned))
                    .unwrap_or_else(|| {
                        format!(
                            "{}-history-assistant-{}",
                            self.provider, self.assistant_index
                        )
                    });
                let request = if self.family == "omp" {
                    self.omp_streams.request(message)
                } else {
                    None
                };
                for block in array(&message["content"]) {
                    match string(&block["type"]){"text" if block["text"].as_str().is_some_and(|s|!s.is_empty())=>out.push(self.timeline(json!({"type":"assistant_message","text":block["text"],"messageId":id}))),"thinking" if block["thinking"].as_str().is_some_and(|s|!s.is_empty())=>{let mut reasoning=json!({"type":"reasoning","text":block["thinking"]});if self.native_ids{reasoning["messageId"]=json!(&id);}out.push(self.timeline(reasoning))},"toolCall"=>{let id=string(&block["id"]);let name=string(&block["name"]);self.tools.insert(id.into(),(name.into(),block["arguments"].clone()));out.extend(self.tool_events(ToolCall { id, name, args: &block["arguments"] },"running",&Value::Null,&Value::Null,true));},_=>{}}
                }
                if let Some(facts) = request {
                    if let Some(event) = out.iter_mut().rfind(|event| {
                        matches!(
                            string(&event["item"]["type"]),
                            "assistant_message" | "reasoning"
                        )
                    }) {
                        event["item"]["ompRequest"] = facts;
                    } else {
                        let mut item = json!({"type":"reasoning","text":""});
                        item["ompRequest"] = facts;
                        if self.native_ids {
                            item["messageId"] = Value::String(id);
                        }
                        out.push(self.timeline(item));
                    }
                }
            }
            "toolResult" => {
                let id = string(&message["toolCallId"]);
                let (name, args) = self
                    .tools
                    .remove(id)
                    .unwrap_or_else(|| (string(&message["toolName"]).into(), Value::Null));
                // Project image blocks directly from the journal rather than
                // cloning potentially large payloads into a second envelope.
                let mut envelope;
                let result = if self.family == "omp"
                    && matches!(name.as_str(), "eval" | "read")
                    && !self.bridged.contains_key(&name)
                {
                    message
                } else {
                    envelope = json!({"content":message["content"]});
                    if let Some(d) = message.get("details") {
                        envelope["details"] = d.clone();
                    }
                    &envelope
                };
                let failed = message["isError"] == true
                    || (self.family == "omp"
                        && name == "web_search"
                        && result["details"]["error"].is_string());
                let error = if failed {
                    json!(if self.family == "omp" {
                        tools::failure(&name, result)
                    } else {
                        tools::text(result).unwrap_or_else(|| "Tool call failed".into())
                    })
                } else {
                    Value::Null
                };
                out.extend(self.returned_tool(id, (name, args), result, failed, &error, true));
            }
            "custom" => {
                if self.family != "omp" {
                    let events = self.extensions.custom(message);
                    out.extend(self.subagents(events));
                }
                if message["display"] != false {
                    let native_id = if self.family == "omp" {
                        first(&[&message["id"]])
                    } else {
                        None
                    };
                    let native = native_id
                        .map(str::to_owned)
                        .or_else(|| self.native_key(message, "message"));
                    let generated = native.is_none();
                    let id = format!(
                        "{}-custom-{}",
                        self.provider,
                        native.unwrap_or_else(|| (self.custom_index + 1).to_string())
                    );
                    if let Some(mut item) = custom_item(&self.family, message, &id) {
                        if generated && (item["callId"] == id || item["type"] == "user_message") {
                            self.custom_index += 1;
                        }
                        if item["type"] == "user_message" {
                            item["messageId"] = json!(format!("{id}-user"));
                        }
                        out.push(self.timeline(item));
                    }
                }
            }
            "bashExecution" => {
                let mut item = json!({"type":"tool_call","callId":format!("{}-bash-{}",self.family,message["timestamp"].as_str().map(str::to_owned).unwrap_or_else(||message["timestamp"].to_string())),"name":"bash","status":if message["cancelled"]==true{"canceled"}else{"completed"},"detail":{"type":"shell","command":message["command"],"exitCode":message["exitCode"]},"error":null});
                item["detail"]["output"] = if self.family == "omp" {
                    bash_output(message)
                } else {
                    message["output"].clone()
                };
                out.push(self.timeline(item));
            }
            _ => {}
        }
        if self.family == "omp"
            && let Some(timestamp) = timestamp(message.get("timestamp"))
        {
            for event in &mut out {
                if event["type"] == "timeline" {
                    event["timestamp"] = json!(timestamp);
                }
            }
        }
        out
    }
}
fn timestamp(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        v => chrono::DateTime::from_timestamp_millis(v.as_i64()?)
            .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
    }
}
fn terminal_error(family: &str, message: &Value) -> String {
    let mut details = Vec::new();
    for key in ["stopReason", "responseModel", "responseId"] {
        if let Some(v) = first(&[&message[key]]) {
            details.push(format!("{key}={v}"));
        }
    }
    if let (Some(p), Some(m)) = (first(&[&message["provider"]]), first(&[&message["model"]])) {
        details.insert(usize::min(1, details.len()), format!("model={p}/{m}"));
    }
    let mut chars = array(&message["content"])
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .enumerate()
        .flat_map(|(index, text)| {
            let separator = if index == 0 { "" } else { "\n\n" };
            separator.chars().chain(text.chars())
        })
        .skip_while(|c| c.is_whitespace());
    let partial: String = chars.by_ref().take(500).collect();
    if !partial.is_empty() {
        // Retain separators at the clipping boundary only for internal whitespace.
        let partial =
            if partial.ends_with(char::is_whitespace) && !chars.any(|c| !c.is_whitespace()) {
                partial.trim_end()
            } else {
                &partial
            };
        details.push(format!("partial={}", json!(partial)));
    }
    let headline = first(&[&message["errorMessage"]])
        .map(str::trim)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{} turn failed", if family == "omp" { "OMP" } else { "Pi" }));
    if details.is_empty() {
        headline
    } else {
        format!("{headline} ({})", details.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omp_todo_changes_keep_completed_tasks_until_a_committed_clear() {
        let mut mapper = Mapper::new("omp", "omp");
        let result = |op: &str, phases: Value, failed: bool| {
            json!({"type":"tool_execution_end","toolCallId":"t","toolName":"todo",
                "isError":failed,"result":{"details":{"op":op,"phases":phases}}})
        };
        for status in ["pending", "in_progress"] {
            let phases = json!([{"name":"Work","tasks":[
                {"content":"read","status":"completed"},{"content":"write","status":status}
            ]}]);
            let events = mapper.map(&result("start", phases, false));
            assert_eq!(events[0]["item"]["items"][0]["completed"], true);
            assert_eq!(events[0]["item"]["items"][1]["status"], status);
        }
        for ignored in [
            json!({"type":"todo_reminder","todos":[{"content":"write","status":"in_progress"}]}),
            result("view", json!([]), false),
            result("drop", json!([]), true),
            result("done", json!([{"name":"Work","tasks":[{}]}]), false),
        ] {
            assert!(!mapper.map(&ignored).iter().any(|e| e["item"]["type"] == "todo"));
        }
        let cleared = mapper.map(&result("drop", json!([]), false));
        assert_eq!(cleared[0]["item"], json!({"type":"todo","items":[]}));
    }

    #[test]
    fn omp_wait_polls_close_on_new_output_and_keep_every_jobs_result() {
        let running = json!({"type":"bash","id":"a","step":"compile","status":"running"});
        let failed = json!({"type":"bash","id":"b","label":"test","status":"failed",
            "resultText":"test output","errorText":"test failed"});
        let wait = |details| {
            tool_item(
                &Mapper::new("omp", "omp"),
                "w",
                "wait",
                &json!({}),
                "completed",
                &json!({"details":details,"content":[{"type":"text","text":"wake notice"}]}),
                &Value::Null,
            )
        };
        let poll = wait(json!({"jobs":[running]}));
        assert_eq!(poll["metadata"]["ompWaitOpen"], true);
        assert_eq!(poll["detail"]["label"], "bash running: compile");
        assert_eq!(
            wait(json!({"interrupted":true}))["metadata"]["ompWaitOpen"],
            true
        );
        for details in [
            json!({"jobs":[running],"hasNewOutput":true}),
            json!({"jobs":[running],"cancelled":[{"id":"c"}]}),
        ] {
            assert_eq!(wait(details)["metadata"]["ompWaitOpen"], false);
        }
        let final_wait = wait(json!({"jobs":[running,failed]}));
        assert_eq!(final_wait["metadata"]["ompWaitOpen"], false);
        assert_eq!(final_wait["metadata"]["ompWaitFailed"], true);
        let text = string(&final_wait["detail"]["text"]);
        for part in ["compile", "test output", "test failed", "wake notice"] {
            assert!(text.contains(part), "{text}");
        }
    }

    #[test]
    fn omp_file_changes_preserve_moves_copies_deletes_and_omissions() {
        let result = json!({"content":[{"type":"text","text":"command output"}],"details":{
        "exitCode":3,"changesOmitted":2,"changes":[
            {"tool":"edit","mode":"execute","args":{"path":"a","rename":"b"},
                "inner":{"path":"/w/b","sourcePath":"/w/a","move":"/w/b","diff":""}},
            {"tool":"write","mode":"execute","args":{"path":"/w/c","content":"copied"},
                "inner":{"resolvedPath":"/w/c"}},
            {"tool":"edit","mode":"execute","args":{"path":"/w/d","op":"delete"},
                "inner":{"path":"/w/d","op":"delete","diffOmitted":true,"diff":""}}
        ]}});
        for (name, args) in [
            ("bash", json!({"command":"run"})),
            ("eval", json!({"code":"run()"})),
        ] {
            let item = tool_item(
                &Mapper::new("omp", "omp"),
                "c",
                name,
                &args,
                "failed",
                &result,
                &json!("failed"),
            );
            let changes = &item["metadata"]["ompFileChanges"];
            assert_eq!(item["error"], "failed");
            assert_eq!(changes[0]["metadata"]["ompSourcePath"], "/w/a");
            assert_eq!(changes[0]["detail"]["filePath"], "/w/b");
            assert_eq!(
                changes[1]["detail"],
                json!({"type":"write","filePath":"/w/c","content":"copied"})
            );
            assert_eq!(changes[2]["metadata"]["ompFileOp"], "delete");
            assert_eq!(changes[2]["metadata"]["ompDiffOmitted"], true);
            assert_eq!(item["metadata"]["ompChangesOmitted"], 2);
            if name == "eval" {
                assert_eq!(item["detail"]["output"]["details"], json!({"exitCode":3}));
                assert_eq!(item["detail"]["output"]["content"], result["content"]);
            } else {
                assert_eq!(item["detail"]["output"], "command output");
            }
        }
        let pi = tool_item(
            &Mapper::new("pi", "pi"),
            "c",
            "bash",
            &json!({"command":"run"}),
            "completed",
            &result,
            &Value::Null,
        );
        assert!(pi["metadata"]["ompFileChanges"].is_null());
    }

    #[test]
    fn omp_multi_file_moves_without_diffs_keep_both_paths_and_failures() {
        let result = json!({"details":{"perFileResults":[
            {"sourcePath":"old","path":"new","move":"new","diff":""},
            {"path":"broken","isError":true,"errorText":"internal","displayErrorText":"no match"}
        ]}});
        let item = tool_item(
            &Mapper::new("omp", "omp"),
            "m",
            "edit",
            &json!({}),
            "completed",
            &result,
            &Value::Null,
        );
        assert_eq!(item["detail"]["filePath"], "new");
        assert_eq!(item["metadata"]["ompPartialFailure"], true);
        assert_eq!(
            item["detail"]["unifiedDiff"],
            "@@ old → new @@\n@@ broken @@\nNot applied: no match"
        );
    }

    #[test]
    fn omp_move_is_one_file_before_and_after_execution() {
        for args in [
            json!({"input":"*** Begin Patch\n*** Update File: a\n*** Move to: b\n*** End Patch"}),
            json!({"input":"<<'EOF'\r\n*** Begin Patch\r\n  *** Update File: a\r\n*** Move to: b\r\n*** End Patch\r\nEOF"}),
            json!({"input":"[a#12AB]\nMV b"}),
            json!({"path":"a","rename":"b"}),
        ] {
            let pending = tool_item(
                &Mapper::new("omp", "omp"),
                "m",
                "edit",
                &args,
                "running",
                &Value::Null,
                &Value::Null,
            );
            assert_eq!(pending["detail"]["filePath"], "b");
            assert_eq!(pending["metadata"]["ompSourcePath"], "a");
            assert!(pending["metadata"]["additionalEditPaths"].is_null());
            let result =
                json!({"details":{"path":"/w/b","sourcePath":"/w/a","move":"/w/b","diff":""}});
            let done = tool_item(
                &Mapper::new("omp", "omp"),
                "m",
                "edit",
                &args,
                "completed",
                &result,
                &Value::Null,
            );
            assert_eq!(done["detail"]["filePath"], "/w/b");
            assert_eq!(done["metadata"]["ompSourcePath"], "/w/a");
        }
    }

    #[test]
    fn background_output_follows_the_job_even_when_a_new_turn_reuses_the_call() {
        let mut mapper = Mapper::new("omp", "omp");
        let start = |command: &str| {
            json!({"type":"tool_execution_start","toolCallId":"c","toolName":"bash",
                "args":{"command":command}})
        };
        let result = |job: &str, state: &str, output: &str| {
            json!({"details":{"async":{"jobId":job,"state":state}},
                "content":[{"type":"text","text":output}]})
        };
        let handoff = |job: &str| {
            json!({"type":"tool_execution_end","toolCallId":"c","toolName":"bash",
                "result":result(job,"running","started"),"isError":false})
        };
        let update = |job: &str, state: &str, output: &str| {
            json!({"type":"tool_execution_update","toolCallId":"c","toolName":"bash",
                "partialResult":result(job,state,output)})
        };
        mapper.begin_turn("first");
        mapper.map(&start("build"));
        let foreground = mapper.map(&json!({"type":"tool_execution_update","toolCallId":"c",
            "toolName":"bash","partialResult":{"content":[{"type":"text","text":"ready"}]}}));
        assert_eq!(foreground[0]["item"]["detail"]["output"], "ready");
        assert_eq!(foreground[0]["item"]["status"], "running");
        assert_eq!(mapper.map(&handoff("a"))[0]["item"]["status"], "running");
        mapper.end_turn();

        let progress = update("a", "running", "started\nall output\n");
        assert!(mapper.has_background_tool(&progress));
        let idle = mapper.map(&progress);
        assert_eq!(idle[0]["turnId"], "first");
        assert_eq!(idle[0]["item"]["status"], "running");
        assert_eq!(idle[0]["item"]["detail"]["output"], "started\nall output\n");

        mapper.begin_turn("second");
        mapper.map(&start("deploy"));
        assert!(mapper.map(&update("other", "running", "wrong")).is_empty());
        let next = mapper.map(&update("a", "running", "flushing"));
        assert_eq!(next.len(), 1);
        assert_eq!(next[0]["item"]["detail"]["command"], "build");
        assert_eq!(next[0]["item"]["detail"]["output"], "flushing");
        mapper.map(&handoff("b"));
        let end = update("a", "completed", "done");
        let done = mapper.map(&end);
        assert_eq!(done[0]["turnId"], "first");
        assert_eq!(done[0]["item"]["status"], "completed");
        assert!(!mapper.has_background_tool(&progress));
        assert!(mapper.map(&progress).is_empty());
        assert!(mapper.map(&end).is_empty());
        let closed = mapper.close_work();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0]["turnId"], "second");
        assert_eq!(closed[0]["item"]["detail"]["command"], "deploy");
        assert_eq!(closed[0]["item"]["status"], "canceled");
    }

    #[test]
    fn background_eval_replaces_progress_and_settles_on_cancellation() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.map(
            &json!({"type":"tool_execution_start","toolName":"eval","toolCallId":"c",
            "args":{"language":"py","code":"run()"}}),
        );
        let mut frame = json!({"type":"tool_execution_end","toolName":"eval","toolCallId":"c",
            "result":{"details":{"async":{"jobId":"e","state":"running"}},"content":[]}});
        assert_eq!(mapper.map(&frame)[0]["item"]["status"], "running");
        frame["type"] = json!("tool_execution_update");
        frame["partialResult"] = frame["result"].take();
        frame["partialResult"]["content"] = json!([{"type":"text","text":"step 2"}]);
        let update = mapper.map(&frame);
        assert_eq!(update[0]["item"]["status"], "running");
        assert_eq!(
            update[0]["item"]["detail"]["output"]["content"][0]["text"],
            "step 2"
        );
        frame["partialResult"]["details"]["async"]["state"] = json!("cancelled");
        assert_eq!(mapper.map(&frame)[0]["item"]["status"], "canceled");
        assert!(mapper.close_work().is_empty());
    }

    #[test]
    fn omp_agent_write_keeps_the_message_during_delivery_and_replay() {
        let args = json!({"path":"agent://Review.A?progress","content":"첫 줄\n  둘째 줄\n"});
        let tool = |events: Vec<Value>| {
            events
                .into_iter()
                .find(|event| event["item"]["type"] == "tool_call")
                .expect("tool timeline item")["item"]
                .take()
        };
        let mut live = Mapper::new("omp", "omp");
        let start = tool(live.map(&json!({"type":"tool_execution_start",
            "toolCallId":"send","toolName":"write","args":args})));
        assert_eq!(start["detail"]["type"], "unknown");
        assert_eq!(start["detail"]["input"], args);
        let update = tool(live.map(&json!({"type":"tool_execution_update","toolCallId":"send",
            "partialResult":{"content":[{"type":"text","text":"Writing..."}]}})));
        assert_eq!(update["detail"]["input"], args);
        assert_eq!(update["detail"]["output"]["text"], "Writing...");
        let result = json!({"content":[{"type":"text","text":"Delivered to Review.A"}],
            "details":{"touchesNoFiles":true,"message":{"op":"send","to":"Review.A"}}});
        let done = tool(live.map(&json!({"type":"tool_execution_end",
            "toolCallId":"send","toolName":"write","result":result})));
        assert_eq!(done["detail"]["input"], args);
        assert_eq!(done["detail"]["output"]["recipient"], "Review.A");
        assert_eq!(done["detail"]["output"]["text"], "Delivered to Review.A");

        let mut replay = Mapper::new("omp", "omp");
        replay.replay_message(
            &json!({"role":"assistant","content":[
                {"type":"toolCall","id":"send","name":"write","arguments":args}
            ]}),
            None,
        );
        let restored = tool(replay.replay_message(
            &json!({"role":"toolResult","toolCallId":"send","toolName":"write",
                "content":result["content"],"details":result["details"]}),
            None,
        ));
        assert_eq!(restored["detail"], done["detail"]);
    }

    #[test]
    fn omp_agent_write_preserves_failed_messages_without_reclassifying_files() {
        let mapper = Mapper::new("omp", "omp");
        let args = json!({"path":"agent://Main","content":"check the build"});
        let failure = json!({"content":[{"type":"text","text":"No live recipient"}]});
        let item = tool_item(
            &mapper,
            "send",
            "write",
            &args,
            "failed",
            &failure,
            &json!("No live recipient"),
        );
        assert_eq!(item["detail"]["input"], args);
        assert_eq!(item["error"], "No live recipient");
        assert_eq!(item["detail"]["output"], json!({"recipient":"Main"}));
        let file = tool_item(
            &mapper,
            "save",
            "write",
            &json!({"path":"./agent://Main","content":"file body"}),
            "completed",
            &json!({"details":{"resolvedPath":"/work/agent:/Main"}}),
            &Value::Null,
        );
        assert_eq!(
            file["detail"],
            json!({"type":"write","filePath":"/work/agent:/Main","content":"file body"})
        );
    }

    #[test]
    fn eval_retains_request_and_results_across_live_updates_and_replay() {
        let args = json!({"title":"오류 상태 집계","language":"py","code":"print('결과')",
            "timeout":30,"reset":false});
        let partial = json!({"content":[{"type":"text","text":"partial result"}]});
        let result = json!({"content":[{"type":"text","text":"example error\n[exit code 3]"}],
            "details":{"title":"not the request title","exitCode":1}});
        let tool = |events: Vec<Value>| {
            events
                .into_iter()
                .find_map(|event| {
                    (event["item"]["type"] == "tool_call").then(|| event["item"].clone())
                })
                .expect("tool timeline item")
        };
        let mut live = Mapper::new("omp", "omp");
        let started = tool(live.map(&json!({"type":"tool_execution_start",
            "toolCallId":"eval-call","toolName":"eval","args":args})));
        assert_eq!(started["status"], "running");
        assert_eq!(started["detail"]["input"], args);
        assert!(started["detail"]["output"].is_null());
        let updated = tool(live.map(&json!({"type":"tool_execution_update",
            "toolCallId":"eval-call","partialResult":partial})));
        assert_eq!(updated["detail"]["input"], args);
        assert_eq!(updated["detail"]["output"], partial);
        let finished = tool(live.map(&json!({"type":"tool_execution_end",
            "toolCallId":"eval-call","toolName":"eval","result":result,"isError":true})));
        assert_eq!(finished["status"], "failed");
        assert_eq!(finished["detail"]["input"], args);
        assert_eq!(finished["detail"]["output"], result);
        assert_eq!(finished["error"], "example error");

        let mut replay = Mapper::new("omp", "omp");
        replay.replay_message(
            &json!({"role":"assistant","content":[
                {"type":"toolCall","id":"eval-call","name":"eval","arguments":args}
            ]}),
            None,
        );
        let restored = tool(replay.replay_message(
            &json!({"role":"toolResult",
            "toolCallId":"eval-call","toolName":"eval","content":result["content"],
            "details":result["details"],"isError":true}),
            None,
        ));
        assert_eq!(restored["detail"], finished["detail"]);
        assert_eq!(restored["status"], "failed");
        assert_eq!(restored["error"], finished["error"]);
    }

    /// OMP 19.5 edits with `@@:open path` sections by default, and one call may change several
    /// files: the card names the file while the edit runs, and a result for several files
    /// keeps each file's diff under its own header. Frames recorded from OMP 19.5.0.
    #[test]
    fn omp_edit_cards_name_their_files_in_every_edit_syntax() {
        let tool = |events: Vec<Value>| {
            events
                .into_iter()
                .find_map(|event| {
                    (event["item"]["type"] == "tool_call").then(|| event["item"].clone())
                })
                .expect("tool timeline item")
        };
        let mut mapper = Mapper::new("omp", "omp");
        let started = tool(
            mapper.map(&json!({"type":"tool_execution_start","toolCallId":"one",
            "toolName":"edit","args":{"input":"@@:open a.txt\n@@:find\nalpha\n@@:rep\nALPHA\n"}})),
        );
        assert_eq!(started["detail"]["type"], "edit");
        assert_eq!(started["detail"]["filePath"], "a.txt");
        let finished = tool(mapper.map(&json!({"type":"tool_execution_end","toolCallId":"one",
            "toolName":"edit","isError":false,"result":{
                "content":[{"type":"text","text":"[a.txt]\n1:ALPHA\n2:keep"}],
                "details":{"diff":"-1|alpha\n+1|ALPHA\n 2|keep","firstChangedLine":1,"op":"update",
                    "path":"/tmp/work/a.txt","oldText":"alpha\nkeep\n","newText":"ALPHA\nkeep\n"}}})));
        assert_eq!(finished["detail"]["filePath"], "/tmp/work/a.txt");
        assert_eq!(
            finished["detail"]["unifiedDiff"],
            "-1|alpha\n+1|ALPHA\n 2|keep"
        );

        let input = "@@:open b.txt\n@@:find\nbeta\n@@:rep\nBETA\n@@:open \"c.txt\"\n@@:find\ngamma\n@@:rep\nGAMMA\n";
        let started = tool(
            mapper.map(&json!({"type":"tool_execution_start","toolCallId":"two",
            "toolName":"edit","args":{"input":input}})),
        );
        assert_eq!(started["detail"]["filePath"], "b.txt");
        assert_eq!(started["metadata"]["additionalEditPaths"], json!(["c.txt"]));
        let finished = tool(mapper.map(&json!({"type":"tool_execution_end","toolCallId":"two",
            "toolName":"edit","isError":false,"result":{
                "content":[{"type":"text","text":"[b.txt]\n1:BETA\n2:keep\n\n[c.txt]\n1:GAMMA\n2:keep"}],
                "details":{"diff":"-1|beta\n+1|BETA\n 2|keep\n-1|gamma\n+1|GAMMA\n 2|keep",
                    "firstChangedLine":1,"perFileResults":[
                    {"path":"/tmp/work/b.txt","diff":"-1|beta\n+1|BETA\n 2|keep","op":"update"},
                    {"path":"/tmp/work/c.txt","diff":"-1|gamma\n+1|GAMMA\n 2|keep","op":"update"}]}}})));
        assert_eq!(finished["status"], "completed");
        assert_eq!(finished["detail"]["filePath"], "/tmp/work/b.txt");
        assert_eq!(
            finished["metadata"]["additionalEditPaths"],
            json!(["/tmp/work/c.txt"])
        );
        assert_eq!(
            finished["detail"]["unifiedDiff"],
            "@@ /tmp/work/b.txt @@\n-1|beta\n+1|BETA\n 2|keep\n@@ /tmp/work/c.txt @@\n-1|gamma\n+1|GAMMA\n 2|keep"
        );

        for (input, paths) in [
            (input, vec!["b.txt", "c.txt"]),
            (
                "<<\"EOF\"\n*** Begin Patch\n  *** Add File: one\n+text\n  *** Move to: not-a-move\n  *** Update File: two\n@@\n *** Delete File: context\n*** Delete File: three\n*** End Patch\nEOF",
                vec!["one", "two", "three"],
            ),
            (
                "<<EOF\n*** Begin Patch\n  *** Add File: preview\n+text",
                vec!["preview"],
            ),
            (
                "@@:open \"first file\"\n@@:find\n\\@@:open literal\n@@:rep\nx\n*** End Patch",
                vec!["first file"],
            ),
            // Rows of another syntax inside a section are file content.
            (
                "@@:begin\n@@:open docs/a b.md\n@@:find\n*** Update File: no.rs\n[no.rs#1a2b]\n@@:rep\nx\n@@:end\n@@:open late.rs\n",
                vec!["docs/a b.md"],
            ),
            // A header that ends in `all` is OMP's directive, not a file.
            (
                "@@:open src/a.rs\n@@:repn\nold\nnew\n@@:open all\n@@:open b.rs all\n",
                vec!["src/a.rs"],
            ),
            (
                "*** Edit File: \"src/a b.rs\" all\nold\n*** Edit File: src/c.rs\n*** Update File: no.rs\n",
                vec!["src/a b.rs", "src/c.rs"],
            ),
            (
                "*** Begin Patch\n*** Update File: src/a.rs\n*** Move to: src/b.rs\n@@\n-old\n+new\n*** Add File: src/c.rs\n+x\n*** End Patch\n",
                vec!["src/a.rs", "src/b.rs", "src/c.rs"],
            ),
            (
                "[src/a.rs#1a2b]\n= 1\nnew\n[src/b.rs#3c4d]\n- 2\n[src/a.rs#1a2b]\n",
                vec!["src/a.rs", "src/b.rs"],
            ),
            ("", vec![]),
        ] {
            assert_eq!(tools::edit_input_paths(input), paths, "{input}");
        }
    }

    #[test]
    fn omp_edit_keeps_applied_hunks_and_rejected_operations_live_and_on_replay() {
        for (details, expected) in [
            (
                json!({"path":"a","diff":"-old\n+new","rejected":"second match missing"}),
                "-old\n+new\nNot applied: second match missing",
            ),
            (
                json!({"rejected":"b: no match","perFileResults":[
                    {"path":"a","diff":"+first"},
                    {"path":"b","diff":"-old\n+new","rejected":"no match"}
                ]}),
                "@@ a @@\n+first\n@@ b @@\n-old\n+new\nNot applied: no match",
            ),
        ] {
            let mut live = Mapper::new("omp", "omp");
            let args = json!({"input":"@@:open a\n@@:find\nold\n@@:rep\nnew"});
            live.map(&json!({"type":"tool_execution_start","toolName":"edit","toolCallId":"e","args":args}));
            let result =
                json!({"content":[{"type":"text","text":"[a]\n-1|old\n+1|new"}],"details":details});
            let item = |events: Vec<Value>| {
                events
                    .into_iter()
                    .find(|e| e["item"]["type"] == "tool_call")
                    .unwrap()["item"]
                    .clone()
            };
            let done = item(
                live.map(&json!({"type":"tool_execution_end","toolName":"edit",
                "toolCallId":"e","isError":true,"result":result})),
            );
            assert_eq!(done["status"], "failed");
            assert_eq!(done["error"], "Edit partially applied");
            assert_eq!(done["detail"]["unifiedDiff"], expected);
            assert_eq!(done["metadata"]["ompPartialFailure"], true);

            let mut replay = Mapper::new("omp", "omp");
            replay.replay_message(
                &json!({"role":"assistant","content":[
                    {"type":"toolCall","id":"e","name":"edit","arguments":args}
                ]}),
                None,
            );
            let restored = item(replay.replay_message(
                &json!({"role":"toolResult","toolName":"edit",
                "toolCallId":"e","isError":true,"content":result["content"],"details":details}),
                None,
            ));
            assert_eq!(restored["detail"], done["detail"]);
            assert_eq!(restored["error"], done["error"]);
        }
    }

    #[test]
    fn omp_bash_history_points_to_the_original_spill_only_when_saved() {
        let mut mapper = Mapper::new("omp", "omp");
        let mut message = json!({"role":"bashExecution","command":"make","output":"tail\n",
            "meta":{"truncation":{"artifactId":"12"}}});
        let rows = mapper.replay_message(&message, None);
        assert_eq!(
            rows[0]["item"]["detail"]["output"],
            "tail\n[Full output: local://12.log]"
        );
        message["meta"] = json!({"artifactError":"open"});
        let rows = mapper.replay_message(&message, None);
        assert_eq!(rows[0]["item"]["detail"]["output"], "tail\n");
    }

    #[test]
    fn omp_edit_counts_applied_files_without_losing_a_failed_files_reason() {
        let item = tool_item(
            &Mapper::new("omp", "omp"),
            "partial",
            "edit",
            &json!({"input":"@@:open a\n@@:open b"}),
            "completed",
            &json!({"details":{"perFileResults":[
                {"path":"a","diff":"","isError":true,"errorText":"no match"},
                {"path":"b","diff":"-old\n+new"}]}}),
            &Value::Null,
        );
        assert_eq!(item["detail"]["filePath"], "b");
        assert!(item["metadata"]["additionalEditPaths"].is_null());
        assert_eq!(
            item["detail"]["unifiedDiff"],
            "@@ a @@\nNot applied: no match\n@@ b @@\n-old\n+new"
        );
    }

    #[test]
    fn omp_read_projects_the_host_original_and_only_verified_fallback_pixels() {
        let temp = tempfile::tempdir().unwrap();
        let mut mapper = Mapper::new("omp", "omp");
        mapper.eval_images = Some(super::super::eval_images::Images {
            blobs: temp.path().join("blobs"),
            cache: temp.path().join("cache"),
        });
        let args = json!({"path":"local://chart.svg:img?q=what"});
        let mut result = json!({
            "details":{"mediaPath":"/work/chart.svg"},
            "content":[
                {"type":"text","text":"chart"},
                {"type":"image","data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="},
                {"type":"image","url":"file:///not-a-capture.png"},
                {"type":"image","url":"https://example.org/not-a-capture.png"}
            ]
        });
        let project = |args: &Value, result: &Value| {
            tool_item(
                &mapper,
                "r",
                "read",
                args,
                "completed",
                result,
                &Value::Null,
            )
        };
        let item = project(&args, &result);
        assert_eq!(item["detail"]["filePath"], args["path"]);
        assert_eq!(item["detail"]["content"], "chart");
        assert_eq!(item["metadata"]["ompReadMediaPath"], "/work/chart.svg");
        let images = array(&item["metadata"]["ompReadImages"]);
        assert_eq!(images[0]["mimeType"], "image/gif");
        let path = url::Url::parse(images[0]["url"].as_str().unwrap())
            .unwrap()
            .to_file_path()
            .unwrap();
        assert!(path.starts_with(temp.path().join("cache")));
        assert_eq!(
            images[1..],
            [json!({"type":"image"}), json!({"type":"image"})]
        );
        result["content"] = json!([]);
        let resumed = project(&Value::Null, &result);
        assert_eq!(resumed["detail"]["filePath"], "/work/chart.svg");
        assert_eq!(resumed["metadata"]["ompReadMediaPath"], "/work/chart.svg");
        assert!(resumed["metadata"]["ompReadImages"].is_null());
        let orphan = project(
            &Value::Null,
            &json!({"content":[
                {"type":"image","data":"blob:sha256:missing"}
            ]}),
        );
        assert_eq!(orphan["detail"]["type"], "plain_text");
        assert_eq!(
            orphan["metadata"]["ompReadImages"],
            json!([{"type":"image"}])
        );
        assert!(!orphan.to_string().contains("blob:sha256:"));
    }

    #[test]
    fn omp_read_preserves_the_git_revision_and_content_returned_by_omp() {
        let args = json!({"path":"a.txt","rev":"HEAD"});
        let started = tool_item(
            &Mapper::new("omp", "omp"),
            "r",
            "read",
            &args,
            "running",
            &Value::Null,
            &Value::Null,
        );
        assert_eq!(started["metadata"]["readRevision"], "HEAD");
        let result = json!({"content":[{"type":"text","text":"raw reply"}],
            "details":{"rev":"HEAD","displayContent":{"text":"committed version"}}});
        let finished = tool_item(
            &Mapper::new("omp", "omp"),
            "r",
            "read",
            &json!({"path":"a.txt"}),
            "completed",
            &result,
            &Value::Null,
        );
        assert_eq!(finished["metadata"]["readRevision"], "HEAD");
        assert_eq!(
            finished["detail"],
            json!({"type":"read","filePath":"a.txt","content":"committed version"})
        );
    }

    /// A failed command ends with `Command exited with code N` before OMP 19.3 and with
    /// `[exit code N]` since; both carry the status in `details.exitCode`.
    #[test]
    fn omp_failed_command_names_its_exit_status_across_notice_formats() {
        for notice in ["Command exited with code 3", "[exit code 3]"] {
            let mut mapper = Mapper::new("omp", "omp");
            mapper.map(&json!({"type":"tool_execution_start","toolCallId":"sh",
                "toolName":"bash","args":{"command":"make"}}));
            let output = format!("Command exited with code 9\nsecond line\n\n\n{notice}");
            let events = mapper.map(&json!({"type":"tool_execution_end","toolCallId":"sh",
                "toolName":"bash","isError":true,
                "result":{"content":[{"type":"text","text":output}],"details":{"exitCode":3}}}));
            let item = events
                .iter()
                .find(|event| event["item"]["type"] == "tool_call")
                .map(|event| &event["item"])
                .expect("tool timeline item");
            assert_eq!(item["status"], "failed", "{notice}");
            assert_eq!(item["error"], "Command exited with code 3", "{notice}");
            assert_eq!(item["detail"]["exitCode"], 3, "{notice}");
            assert_eq!(item["detail"]["output"], output, "{notice}");
        }
    }

    #[test]
    fn omp_cost_gate_overrides_a_successful_tool_message_but_not_the_next_run() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.begin_turn("first");
        mapper.map(&json!({"type":"agent_start"}));
        mapper.map(
            &json!({"type":"notice","level":"error","source":"cost-gate","message":"Cap reached"}),
        );
        let end = json!({"type":"agent_end","isTerminal":true,
            "messages":[{"role":"assistant","stopReason":"toolUse"}]});
        let events = mapper.map(&end);
        assert_eq!(events.last().unwrap()["type"], "turn_failed");
        assert_eq!(events.last().unwrap()["error"], "Cap reached");
        mapper.begin_turn("second");
        mapper.map(&json!({"type":"agent_start"}));
        let warning = mapper.map(&json!({"type":"notice","level":"warning",
            "source":"cost-gate","message":"Approaching the limit"}));
        assert_eq!(warning[0]["item"]["message"], "Approaching the limit");
        assert_eq!(mapper.map(&end).last().unwrap()["type"], "turn_completed");
    }

    #[test]
    fn process_exit_reports_session_end_during_and_between_turns() {
        for family in ["pi", "omp"] {
            let mut mapper = Mapper::new(family, family);
            for active in [false, true] {
                if active {
                    mapper.begin_turn("turn");
                }
                let events = mapper.map(&json!({"type":"process_exit","error":"terminated"}));
                let terminal = events.last().unwrap();
                assert_eq!(terminal["type"], "turn_failed");
                assert_eq!(terminal["sessionEnded"], true);
                assert_eq!(terminal["error"], "terminated");
                assert_eq!(
                    terminal["turnId"],
                    if active { json!("turn") } else { Value::Null }
                );
                assert!(mapper.turn.is_none());
            }
        }
    }

    #[test]
    fn extension_command_output_is_the_reply_unless_the_agent_starts() {
        let text = "Kiro profiles\n\nWork — arn:profile/a";
        let posted = json!({"type":"message_end","message":{"role":"custom",
            "customType":"kiro-command","display":true,"content":text}});
        for family in ["pi", "omp"] {
            let mut mapper = Mapper::new(family, family);
            mapper.begin_turn("command");
            assert!(mapper.map(&posted).is_empty(), "{family}");
            let events = mapper.map(&json!({"type":"prompt_result","agentInvoked":false}));
            assert_eq!(
                events[0]["item"],
                json!({"type":"assistant_message","text":text}),
                "{family}"
            );
            assert_eq!(events[1]["type"], "turn_completed", "{family}");

            mapper.begin_turn("prompt");
            assert!(mapper.map(&posted).is_empty(), "{family}");
            let started = mapper.map(&json!({"type":"agent_start"}));
            let running = mapper.map(&posted);
            for events in [started, running] {
                assert_eq!(events[0]["item"]["type"], "tool_call", "{family}");
                assert_eq!(events[0]["item"]["name"], "kiro-command", "{family}");
                assert_eq!(events[0]["item"]["detail"]["text"], text, "{family}");
            }
        }
    }

    #[test]
    fn omp_background_child_survives_non_operator_parent_failure_and_abort() {
        for terminal in [
            json!({"type":"agent_end","messages":[{"role":"assistant","stopReason":"aborted"}]}),
            json!({"type":"agent_end","messages":[{"role":"assistant","errorMessage":"failed"}]}),
            json!({"type":"prompt_result","agentInvoked":false,"error":"failed"}),
            json!({"type":"interrupt"}),
        ] {
            let mut mapper = Mapper::new("omp", "omp");
            mapper.begin_turn("first");
            mapper.map(&json!({"type":"tool_execution_start","toolCallId":"spawn","toolName":"task","args":{}}));
            mapper.map(
                &json!({"type":"subagent_lifecycle","payload":{"id":"child","agent":"scout",
                "parentToolCallId":"spawn","sessionFile":"/tmp/child.jsonl","status":"running"}}),
            );
            mapper.map(&json!({"type":"tool_execution_end","toolCallId":"spawn","toolName":"task",
                "result":{"details":{"async":true,"results":[],"progress":[{"id":"child","status":"pending"}]}}}));
            let first = mapper.map(
                &json!({"type":"agent_end","messages":[{"role":"assistant","stopReason":"stop"}]}),
            );
            assert_eq!(first.last().unwrap()["type"], "turn_completed");
            mapper.map(
                &json!({"type":"subagent_progress","payload":{"parentToolCallId":"spawn",
                "sessionFile":"/tmp/child.jsonl",
                "progress":{"id":"child","status":"running","recentOutput":["still working"]}}}),
            );
            mapper.begin_turn("later");
            let events = if terminal["type"] == "interrupt" {
                let events = mapper.cancel_work();
                mapper.end_turn();
                events
            } else {
                mapper.map(&terminal)
            };
            assert!(
                !events.iter().any(|e| e["type"] == "provider_subagent"),
                "{terminal}: {events:?}"
            );
            let mut card = json!({"type":"sub_agent"});
            mapper.extensions.card("spawn", &mut card);
            assert_eq!(card["childSessionId"], "/tmp/child.jsonl");
            assert!(card["log"].as_str().unwrap().contains("still working"));
            let rows = mapper.map(&json!({"type":"subagent_event","payload":{"id":"child",
                "event":{"type":"message_end","message":{"role":"assistant","timestamp":123,
                    "content":[{"type":"text","text":"survived"}]}}}}));
            assert_eq!(rows[0]["event"]["id"], "child");
            assert_eq!(rows[0]["event"]["item"]["text"], "survived");
            let completed = mapper.map(
                &json!({"type":"subagent_lifecycle","payload":{"id":"child","status":"completed"}}),
            );
            assert_eq!(completed[0]["event"]["status"], "completed");
            assert_eq!(completed[0]["event"]["source"]["path"], "/tmp/child.jsonl");
        }
    }

    #[test]
    fn omp_user_stop_discards_prior_task_frames_but_allows_reused_child_id() {
        let mut mapper = Mapper::new("omp", "omp");
        let lifecycle = |owner: &str, status: &str| {
            json!({
                "type":"subagent_lifecycle",
                "payload":{"id":"worker","status":status,"parentToolCallId":owner}
            })
        };
        mapper.begin_turn("first");
        mapper.map(&lifecycle("old", "started"));
        let stopped = mapper.interrupt_omp_child("worker", "old");
        assert_eq!(stopped[0]["event"]["status"], "canceled");
        mapper.end_turn();
        mapper.begin_turn("replacement");
        assert!(mapper.map(&lifecycle("old", "started")).is_empty());
        assert!(
            mapper
                .map(&json!({"type":"subagent_lifecycle",
            "payload":{"id":"worker","status":"started"}}))
                .is_empty()
        );
        let restarted = mapper.map(&lifecycle("new", "started"));
        assert_eq!(restarted[0]["event"]["status"], "running");
        assert!(mapper.map(&lifecycle("old", "aborted")).is_empty());
        assert!(
            mapper
                .map(&json!({"type":"subagent_progress",
            "payload":{"progress":{"id":"worker","parentToolCallId":"old","status":"completed"}}}))
                .is_empty()
        );
        assert!(
            mapper
                .map(&json!({"type":"subagent_event","payload":{
                    "id":"worker","parentToolCallId":"old",
                    "event":{"type":"message_end","message":{"role":"assistant",
                        "content":[{"type":"text","text":"obsolete answer"}]}}
                }}))
                .is_empty()
        );
        let stale = mapper.map(&json!({"type":"message_end","message":{
            "role":"custom","customType":"async-result","display":true,"content":"obsolete answer",
            "details":{"jobs":[{"agentId":"worker","type":"task","status":"failed"}]}
        }}));
        assert!(stale.is_empty());
        assert_eq!(mapper.running_omp_children(), ["worker"]);
        let finished = mapper.map(&lifecycle("new", "completed"));
        assert_eq!(finished[0]["event"]["status"], "completed");
    }

    #[test]
    fn late_cancel_ack_does_not_hide_an_async_result_from_a_replacement_worker() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.begin_turn("turn");
        for owner in ["first", "second"] {
            mapper.map(&json!({"type":"subagent_lifecycle","payload":{
                "id":"worker","status":"started","parentToolCallId":owner
            }}));
        }
        assert!(mapper.interrupt_omp_child("worker", "first").is_empty());
        for stale in [
            json!({"type":"subagent_lifecycle","payload":{
                "id":"worker","parentToolCallId":"unrelated","status":"completed"}}),
            json!({"type":"subagent_lifecycle","payload":{
                "id":"worker","parentToolCallId":"first","status":"aborted"}}),
            json!({"type":"subagent_progress","payload":{"progress":{
                "id":"worker","parentToolCallId":"first","status":"failed"}}}),
            json!({"type":"tool_execution_end","toolName":"task","toolCallId":"first",
                "result":{"details":{"progress":[{"id":"worker","status":"pending"}]}}}),
        ] {
            assert!(
                !mapper
                    .map(&stale)
                    .iter()
                    .any(|event| event["type"] == "provider_subagent"),
                "{stale}"
            );
        }
        assert_eq!(mapper.omp_owner("worker"), Some("second"));
        let delivered = mapper.map(&json!({"type":"message_end","message":{
            "role":"custom","customType":"async-result","display":true,"content":"new answer",
            "details":{"jobs":[{"agentId":"worker","type":"task","status":"completed"}]}
        }}));
        assert!(
            delivered
                .iter()
                .any(|e| e["event"]["id"] == "worker" && e["event"]["status"] == "completed")
        );
    }

    #[test]
    fn omp_process_exit_and_close_terminalize_only_running_children() {
        for close in [false, true] {
            let mut mapper = Mapper::new("omp", "omp");
            for (id, status) in [
                ("running", "running"),
                ("done", "completed"),
                ("bad", "failed"),
            ] {
                mapper
                    .map(&json!({"type":"subagent_lifecycle","payload":{"id":id,"status":status}}));
            }
            let events = if close {
                mapper.close_work()
            } else {
                mapper.map(&json!({"type":"process_exit"}))
            };
            let children: Vec<_> = events
                .iter()
                .filter(|e| e["type"] == "provider_subagent")
                .collect();
            assert_eq!(children.len(), 1);
            assert_eq!(children[0]["event"]["id"], "running");
            assert_eq!(children[0]["event"]["status"], "canceled");
            assert!(
                mapper.close_work().is_empty(),
                "terminalization is idempotent"
            );
        }
    }

    #[test]
    fn subagent_polling_emits_only_real_pi_step_changes() {
        let dir = tempfile::tempdir().unwrap();
        let status = dir.path().join("status.json");
        let mut mapper = Mapper::new("pi", "pi");
        mapper.map(
            &json!({"type":"tool_execution_start","toolCallId":"spawn","toolName":"subagent",
            "args":{"agent":"scout","task":"Inspect","async":true}}),
        );
        assert!(!mapper.has_pending_poll()); // The start frame has no status file.
        mapper.map(&json!({"type":"tool_execution_end","toolCallId":"spawn","toolName":"subagent",
            "result":{"details":{"mode":"parallel","results":[],"asyncId":"bg","asyncDir":dir.path()}}}));
        assert!(mapper.has_pending_poll());
        let mut snapshot = json!({"state":"running","steps":[
            {"agent":"scout","status":"running","sessionFile":"/tmp/scout.jsonl"},
            {"agent":"worker","status":"running"}
        ]});
        std::fs::write(&status, snapshot.to_string()).unwrap();
        let first = mapper.poll();
        assert_eq!(first.len(), 3); // remove the single launch placeholder, add two steps
        assert_eq!(first[1]["event"]["source"]["file"], "/tmp/scout.jsonl");
        assert_eq!(mapper.drain_child_sessions().len(), 1);

        // Four successive 250 ms production ticks: no duplicate upserts.
        let unchanged: usize = (0..4).map(|_| mapper.poll().len()).sum();
        assert_eq!(unchanged, 0);
        assert!(mapper.drain_child_sessions().is_empty());
        snapshot["steps"][0]["logBytes"] = json!(128);
        std::fs::write(&status, snapshot.to_string()).unwrap();
        assert!(
            mapper.poll().is_empty(),
            "a changed file may project the same step"
        );

        snapshot["steps"][0]["status"] = json!("completed");
        std::fs::write(&status, snapshot.to_string()).unwrap();
        let changed = mapper.poll();
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0]["event"]["id"], "spawn:0");
        assert_eq!(changed[0]["event"]["status"], "completed");
        assert!(mapper.poll().is_empty()); // The silent sibling stays running while its owner lives.
        assert!(mapper.has_pending_poll());
        let exited = mapper.map(&json!({"type":"process_exit"}));
        let children: Vec<_> = exited
            .iter()
            .filter(|e| e["type"] == "provider_subagent")
            .collect();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0]["event"]["id"], "spawn:1");
        assert_eq!(children[0]["event"]["status"], "canceled");
        assert!(!mapper.has_pending_poll());
        assert!(
            mapper.poll().is_empty(),
            "the abandoned file is no longer watched"
        );
    }

    #[test]
    fn omp_mapper_needs_a_poll_only_for_a_dirty_task_card() {
        use std::time::{Duration, Instant};

        let mut mapper = Mapper::new("omp", "omp");
        mapper.map(&json!({"type":"tool_execution_start","toolCallId":"spawn",
            "toolName":"task","args":{}}));
        mapper.map(&json!({"type":"subagent_lifecycle","payload":{
            "id":"child","status":"started","parentToolCallId":"spawn"
        }}));
        assert!(
            !mapper.has_pending_poll(),
            "initial card was emitted immediately"
        );

        let throttle = &mut mapper.card_updates.get_mut("spawn").unwrap().0;
        // Force a recent prior emission without relying on the test's wall time.
        *throttle = Instant::now() + Duration::from_secs(60);
        mapper.map(&json!({"type":"subagent_progress","payload":{
            "parentToolCallId":"spawn",
            "progress":{"id":"child","status":"running","recentOutput":["new output"]}
        }}));
        assert!(mapper.has_pending_poll());
        mapper.card_updates.get_mut("spawn").unwrap().0 =
            Instant::now() - Duration::from_millis(500);
        assert!(
            mapper
                .poll()
                .iter()
                .any(|event| event["item"]["callId"] == "spawn")
        );
        assert!(!mapper.has_pending_poll());
    }

    #[test]
    fn subagent_omp_roster_preserves_quiet_children_and_settles_only_missing_ones() {
        let mut mapper = Mapper::new("omp", "omp");
        assert!(!mapper.has_running_omp_children());
        for id in ["stale", "quiet"] {
            let started = json!({"type":"subagent_lifecycle",
                "payload":{"id":id,"status":"started","agent":"scout"}});
            assert_eq!(mapper.map(&started).len(), 1);
            assert!(mapper.map(&started).is_empty());
        }
        assert!(mapper.has_running_omp_children());
        let progress = json!({"type":"subagent_progress","payload":{
            "progress":{"id":"stale","status":"running","recentOutput":["unchanged descriptor"]}
        }});
        assert_eq!(
            (0..4).map(|_| mapper.map(&progress).len()).sum::<usize>(),
            0
        );
        let candidates = mapper.running_omp_children();
        let active = HashSet::from(["quiet"]);
        let settled = mapper.settle_missing_omp_children(&candidates, &active);
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0]["event"]["id"], "stale");
        assert_eq!(settled[0]["event"]["status"], "canceled");
        assert_eq!(mapper.running_omp_children(), ["quiet"]);
        assert!(
            mapper
                .settle_missing_omp_children(&candidates, &active)
                .is_empty()
        );
        assert!(
            mapper.map(&progress).is_empty(),
            "late progress cannot undo settlement"
        );

        let terminal = mapper.map(&json!({"type":"message_end","message":{
            "role":"custom","customType":"async-result","display":false,
            "details":{"jobs":[{"type":"task","agentId":"stale","status":"completed"}]}
        }}));
        assert_eq!(terminal[0]["event"]["status"], "completed");
    }

    #[test]
    fn omp_async_delivery_updates_only_known_children_without_overriding_native_terminal() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.map(&json!({"type":"tool_execution_start","toolCallId":"spawn","toolName":"task","args":{}}));
        mapper.map(&json!({"type":"subagent_lifecycle","payload":{"id":"native","parentToolCallId":"spawn","status":"failed"}}));
        let discovered = mapper.map(
            &json!({"type":"tool_execution_end","toolCallId":"spawn","toolName":"task",
            "result":{"details":{"results":[],"progress":[
                {"id":"first","agent":"scout","status":"pending"},
                {"id":"second","agent":"worker","status":"pending"},
                {"id":"third","agent":"worker","status":"pending"},
                {"id":"native","agent":"worker","status":"pending"}
            ]}}}),
        );
        let children: Vec<_> = discovered
            .iter()
            .filter(|e| e["type"] == "provider_subagent")
            .collect();
        assert_eq!(children.len(), 3);
        assert!(
            children
                .iter()
                .all(|e| e["event"]["status"] == "running" && e["event"]["toolCallId"] == "spawn")
        );
        let custom = json!({"role":"custom","customType":"async-result","display":false,
        "content":"<task-result id=\"second\" status=\"failed\">untrusted quoted result</task-result>",
        "details":{"jobs":[
            {"type":"task","agentId":"first","status":"completed"},
            {"type":"task","agentId":"native","status":"completed"},
            {"type":"task","agentId":"unknown","status":"failed"},
            {"type":"bash","jobId":"second","status":"completed"},
            {"type":"task","agentId":"third","status":"failed"}
        ]}});
        let completed = mapper.map(&json!({"type":"message_end","message":custom}));
        let children: Vec<_> = completed
            .iter()
            .filter(|e| e["type"] == "provider_subagent")
            .collect();
        assert_eq!(children.len(), 2);
        assert_eq!(children[0]["event"]["id"], "first");
        assert_eq!(children[0]["event"]["status"], "completed");
        assert_eq!(children[1]["event"]["id"], "third");
        assert_eq!(children[1]["event"]["status"], "failed");
        let closed = mapper.close_work();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0]["event"]["id"], "second");
        assert_eq!(closed[0]["event"]["status"], "canceled");
    }

    #[test]
    fn omp_task_labels_refine_a_running_card_and_survive_sparse_terminal_frames() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.map(
            &json!({"type":"tool_execution_start","toolName":"task","toolCallId":"spawn",
            "args":{"tasks":[{"name":"scout","task":"Trace the flaky retry"}]}}),
        );
        mapper.map(&json!({"type":"subagent_lifecycle","payload":{"id":"child",
            "parentToolCallId":"spawn","index":0,"agent":"scout","status":"started"}}));
        let update = json!({"type":"tool_execution_update","toolName":"task","toolCallId":"spawn",
            "partialResult":{"details":{"progress":[{"id":"child","index":0,"status":"pending",
                "description":"Trace retries"}]}}});
        let labeled = mapper.map(&update);
        assert_eq!(labeled[0]["item"]["detail"]["description"], "Trace retries");
        assert!(
            labeled[0]["item"]["detail"]["log"]
                .as_str()
                .unwrap()
                .contains("Trace the flaky retry")
        );
        assert_eq!(labeled[1]["event"]["description"], "Trace retries");
        assert!(
            !mapper
                .map(&update)
                .iter()
                .any(|e| e["type"] == "provider_subagent")
        );
        mapper.map(
            &json!({"type":"subagent_progress","payload":{"parentToolCallId":"spawn",
            "assignment":"Trace the flaky retry","progress":{"id":"child","status":"running"}}}),
        );
        let ended = mapper.map(&json!({"type":"tool_execution_end","toolCallId":"spawn",
            "toolName":"task","result":{"details":{"results":[{"id":"child","description":null}]}}}));
        assert_eq!(ended[0]["item"]["detail"]["description"], "Trace retries");
        assert_eq!(ended[1]["event"]["description"], "Trace retries");
        assert_eq!(ended[1]["event"]["title"], "scout");
        assert_eq!(ended[1]["event"]["status"], "completed");
    }

    #[test]
    fn omp_task_late_label_keeps_the_original_turn_and_terminal_outcome() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.begin_turn("original");
        mapper.map(
            &json!({"type":"tool_execution_start","toolName":"task","toolCallId":"spawn",
            "args":{"task":"Check the parser"}}),
        );
        mapper.map(
            &json!({"type":"tool_execution_end","toolName":"task","toolCallId":"spawn",
            "result":{"details":{"async":{"type":"task","jobId":"child","state":"running"},
                "progress":[{"id":"child","index":0,"status":"running"}]}}}),
        );
        mapper.end_turn();
        mapper.map(
            &json!({"type":"subagent_lifecycle","payload":{"id":"child","index":0,
            "parentToolCallId":"spawn","status":"failed"}}),
        );
        let update = |index: u64| {
            json!({"type":"tool_execution_update","toolCallId":"spawn",
            "toolName":"task","partialResult":{"details":{"async":{"type":"task","jobId":"child",
            "state":"completed"},"progress":[{"id":"child","status":"running","index":index,
            "description":"Check parsing"}]}}})
        };
        assert!(mapper.has_background_tool(&update(0)));
        assert!(mapper.map(&update(1)).is_empty());
        let events = mapper.map(&update(0));
        assert_eq!(events[0]["turnId"], "original");
        assert_eq!(events[0]["item"]["status"], "completed");
        assert_eq!(events[0]["item"]["detail"]["description"], "Check parsing");
        assert_eq!(
            events[1]["event"],
            json!({"type":"upsert","id":"child","description":"Check parsing"})
        );
        assert!(!mapper.has_running_omp_children());
        assert!(mapper.map(&update(0)).is_empty());
        mapper.map(
            &json!({"type":"subagent_lifecycle","payload":{"id":"child","index":1,
            "parentToolCallId":"next","status":"started"}}),
        );
        assert!(!mapper.has_background_tool(&update(0)));
        assert!(mapper.map(&update(0)).is_empty());
        assert_eq!(mapper.omp_owner("child"), Some("next"));
    }

    #[test]
    fn omp_task_job_updates_settle_only_matching_unfinished_children() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.map(
            &json!({"type":"tool_execution_end","toolName":"task","toolCallId":"spawn",
            "result":{"details":{"async":{"type":"task","state":"running"},"progress":[
                {"id":"a","index":0,"description":"Look up calls","status":"running"},
                {"id":"b","index":1,"status":"pending"},
                {"id":"c","index":2,"status":"failed"}]}}}),
        );
        let frame = json!({"type":"tool_execution_update","toolCallId":"spawn","toolName":"task",
            "partialResult":{"details":{"async":{"type":"task","state":"failed"},"progress":[
                {"id":"a","index":0,"status":"completed"},
                {"id":"b","index":1,"status":"aborted","description":"Review"},
                {"id":"c","index":2,"status":"completed"},
                {"id":"unknown","index":3,"status":"completed"}]}}});
        let mut stale = frame.clone();
        stale["toolCallId"] = json!("old");
        assert!(mapper.map(&stale).is_empty());
        assert!(mapper.has_background_tool(&frame));
        let events = mapper.map(&frame);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["event"]["id"], "a");
        assert_eq!(events[0]["event"]["status"], "completed");
        assert_eq!(events[1]["event"]["id"], "b");
        assert_eq!(events[1]["event"]["status"], "canceled");
        assert_eq!(events[1]["event"]["description"], "Review");
        assert!(!mapper.has_running_omp_children());
        assert!(!mapper.has_background_tool(&frame));
        assert!(mapper.map(&frame).is_empty());
    }

    #[test]
    fn omp_task_completion_identity_preserves_native_alias_precedence() {
        for (role, tool_name, custom_type) in
            [("toolResult", "wait", ""), ("custom", "", "async-result")]
        {
            let message = json!({"role":role,"toolName":tool_name,"customType":custom_type,
            "details":{"jobs":[
                {"type":"task","agentId":"agent","jobId":"job","id":"fallback","status":"completed"},
                {"type":"task","agentId":"","jobId":"job","id":"fallback","status":"failed"},
                {"type":"task","agentId":" ","jobId":"","id":"fallback","status":"canceled"},
                {"type":"task","id":"","status":"completed"}
            ]}});
            assert_eq!(
                omp_task_completions(&message).collect::<Vec<_>>(),
                [
                    ("agent", "completed"),
                    ("job", "failed"),
                    ("fallback", "canceled")
                ]
            );
        }
    }

    #[test]
    fn omp_task_wait_delivery_requires_native_terminal_jobs_and_preserves_respawns() {
        let mut mapper = Mapper::new("omp", "omp");
        let spawn = |owner: &str| {
            json!({"type":"tool_execution_end","toolCallId":owner,"toolName":"task",
            "result":{"details":{"progress":[
                {"id":"done","status":"pending"},{"id":"bad","status":"pending"},
                {"id":"stopped","status":"pending"},{"id":"active","status":"pending"}
            ]}}})
        };
        let delivery = json!({"role":"toolResult","toolName":"wait","details":{"jobs":[
            {"type":"task","id":"done","status":"completed"},
            {"type":"task","id":"bad","status":"failed"},
            {"type":"task","id":"stopped","status":"canceled"},
            {"type":"task","id":"unknown","status":"completed"},
            {"type":"bash","id":"active","status":"completed"},
            {"type":"task","id":"active","status":"running"},
            {"type":"task","id":"active","status":"pending"},
            {"type":"task","id":"active","status":"queued"},
            {"type":"task","id":"active","status":"unknown"}
        ]},"content":[{"type":"text","text":"<task-result id=\"active\" status=\"completed\">"}]});
        assert!(
            mapper
                .map(&json!({"type":"message_end","message":delivery}))
                .is_empty()
        );
        mapper.map(&spawn("first"));
        for (role, name) in [
            ("user", "wait"),
            ("assistant", "wait"),
            ("toolResult", "bash"),
        ] {
            let mut foreign = delivery.clone();
            foreign["role"] = json!(role);
            foreign["toolName"] = json!(name);
            assert!(
                !mapper
                    .map(&json!({"type":"message_end","message":foreign}))
                    .iter()
                    .any(|e| e["type"] == "provider_subagent")
            );
        }
        let events = mapper.map(&json!({"type":"message_end","message":delivery}));
        let statuses: Vec<_> = events
            .iter()
            .map(|e| {
                (
                    e["event"]["id"].as_str().unwrap(),
                    e["event"]["status"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            statuses,
            [
                ("done", "completed"),
                ("bad", "failed"),
                ("stopped", "canceled")
            ]
        );
        assert!(
            mapper
                .map(&json!({"type":"message_end","message":delivery}))
                .is_empty()
        );
        let restarted = mapper.map(&spawn("second"));
        let children: Vec<_> = restarted
            .iter()
            .filter(|e| e["type"] == "provider_subagent")
            .collect();
        assert_eq!(children.len(), 4);
        assert!(
            children
                .iter()
                .all(|e| e["event"]["status"] == "running" && e["event"]["toolCallId"] == "second")
        );
        let closed = mapper.close_work();
        assert_eq!(closed.len(), 4);
    }

    #[test]
    fn streams_missing_snapshots_and_reconciles_terminal_content() {
        let mut mapper = Mapper::new("pi", "custom-pi");
        mapper.begin_turn("turn");
        let first=mapper.map(&json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"hello"}}));
        let id = first[0]["item"]["messageId"].clone();
        assert_eq!(first[0]["provider"], "custom-pi");
        assert_eq!(first[0]["turnId"], "turn");
        let second=mapper.map(&json!({"type":"message_update","message":{"role":"assistant","content":[{"type":"text","text":"hello world"}]}}));
        assert_eq!(second[0]["item"]["text"], " world");
        assert_eq!(second[0]["item"]["messageId"], id);
        let end=mapper.map(&json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"hello world"}]}}));
        assert!(end.is_empty());
    }

    #[test]
    fn cumulative_snapshots_do_not_repeat_queued_text_or_thinking_deltas() {
        for family in ["pi", "omp"] {
            for thinking in [false, true] {
                let mut mapper = Mapper::new(family, family);
                mapper.begin_turn("turn");
                let event_type = if thinking {
                    "thinking_delta"
                } else {
                    "text_delta"
                };
                let item_type = if thinking {
                    "reasoning"
                } else {
                    "assistant_message"
                };
                let snapshot = |text: &str| {
                    let block = if thinking {
                        json!({"type":"thinking","thinking":text})
                    } else {
                        json!({"type":"text","text":text})
                    };
                    json!({"role":"assistant","responseId":"response","content":[block]})
                };
                let mut events = Vec::new();
                for (delta, text) in [
                    ("원본 ", "원본 대화"),
                    ("대화", "원본 대화"),
                    (" 기록", "원본 대화 기록"),
                ] {
                    events.extend(mapper.map(&json!({
                        "type":"message_update",
                        "message":snapshot(text),
                        "assistantMessageEvent":{"type":event_type,"delta":delta}
                    })));
                }
                events.extend(mapper.map(&json!({
                    "type":"message_end",
                    "message":snapshot("원본 대화 기록을 복구했어.")
                })));
                let rendered: String = events
                    .iter()
                    .filter(|event| event["item"]["type"] == item_type)
                    .filter_map(|event| event["item"]["text"].as_str())
                    .collect();
                assert_eq!(
                    rendered, "원본 대화 기록을 복구했어.",
                    "{family} {item_type}"
                );
            }
        }
    }

    #[test]
    fn snapshotless_repeated_deltas_remain_distinct_content() {
        for family in ["pi", "omp"] {
            let mut mapper = Mapper::new(family, family);
            mapper.begin_turn("turn");
            let mut events = Vec::new();
            for _ in 0..2 {
                events.extend(mapper.map(&json!({
                    "type":"message_update",
                    "assistantMessageEvent":{"type":"text_delta","delta":"하"}
                })));
            }
            events.extend(mapper.map(&json!({
                "type":"message_end",
                "message":{"role":"assistant","content":[{"type":"text","text":"하하"}]}
            })));
            let rendered: String = events
                .iter()
                .filter(|event| event["item"]["type"] == "assistant_message")
                .filter_map(|event| event["item"]["text"].as_str())
                .collect();
            assert_eq!(rendered, "하하", "{family}");
        }
    }

    #[test]
    fn omp_approval_returns_native_choice_instead_of_question_answer() {
        let mut mapper = Mapper::new("omp", "work-omp");
        let events=mapper.map(&json!({"type":"extension_ui_request","id":"approve-1","method":"select","title":"Allow tool: bash\nCommand: printf hello","options":["Approve","Deny"]}));
        assert_eq!(events[0]["request"]["kind"], "tool");
        assert_eq!(
            events[0]["request"]["detail"],
            json!({"type":"shell","command":"printf hello"})
        );
        assert_eq!(
            mapper
                .permission_response("approve-1", &json!({"behavior":"allow"}))
                .unwrap(),
            json!({"type":"extension_ui_response","id":"approve-1","value":"Approve"})
        );
        assert!(mapper.pending_permissions().is_empty());
    }

    #[test]
    fn omp_plan_approval_requires_an_explicit_choice_and_preserves_the_preview() {
        let mut mapper = Mapper::new("omp", "work-omp");
        let path = if cfg!(windows) {
            r"C:\OMP\Review #L2 %20.md"
        } else {
            "/home/agent/OMP/Review #L2 %20.md"
        };
        let ask = json!({
            "type":"extension_ui_request","method":"select","id":"review","approval":true,
            "title":"Approve plan \"Release\" and start implementation?\n\n# Release\n\nCheck logs\n…",
            "options":["Approve and execute","Refine plan"],"initialIndex":0,"planFilePath":path
        });
        let events = mapper.map(&ask);
        let request = &events[0]["request"];
        assert_eq!(request["metadata"]["planFilePath"], ask["planFilePath"]);
        assert_eq!(request["input"]["questions"][0]["question"], ask["title"]);
        assert!(mapper.drain_responses().is_empty());
        for invalid in [
            json!({"behavior":"allow"}),
            json!({"behavior":"allow","selectedActionId":"approve"}),
            json!({"behavior":"allow","updatedInput":{"answers":{"Response":"Approve"}}}),
            json!({"behavior":"allow","updatedInput":{"selections":{
                "Response":{"options":["Approve and execute","Refine plan"]}
            }}}),
        ] {
            assert!(mapper.permission_response("review", &invalid).is_err());
            assert_eq!(mapper.pending_permissions(), std::slice::from_ref(request));
        }
        for label in ["Refine plan", "Approve and execute"] {
            let answer = json!({"behavior":"allow","updatedInput":{
                "selections":{"Response":{"options":[label]}}
            }});
            assert_eq!(
                mapper.permission_response("review", &answer).unwrap(),
                json!({"type":"extension_ui_response","id":"review","value":label})
            );
            assert!(mapper.pending_permissions().is_empty());
            mapper.map(&ask);
        }
        assert_eq!(
            mapper
                .permission_response("review", &json!({"behavior":"deny"}))
                .unwrap(),
            json!({"type":"extension_ui_response","id":"review","cancelled":true})
        );
    }

    #[test]
    fn omp_plan_approval_only_exposes_an_absolute_path_on_a_marked_select() {
        let mut ask = json!({"type":"extension_ui_request","method":"select","id":"review",
            "title":"Proceed?","options":["Approve and execute","Refine plan"],
            "planFilePath":std::env::temp_dir().join("PLAN.md")});
        let no_file = |family, event: &Value| {
            let mut mapper = Mapper::new(family, family);
            let events = mapper.map(event);
            assert!(
                events[0]["request"]["metadata"]
                    .get("planFilePath")
                    .is_none()
            );
        };
        no_file("omp", &ask);
        ask["approval"] = json!(true);
        no_file("pi", &ask);
        for path in ["local://PLAN.md", "../PLAN.md", "https://example.org/plan"] {
            ask["planFilePath"] = json!(path);
            no_file("omp", &ask);
        }
    }

    #[test]
    fn omp_approval_anchors_preserve_the_dialog_id_and_nested_call_identity() {
        let mut mapper = Mapper::new("omp", "work-omp");
        mapper.begin_turn("this-turn");
        let mut select = json!({"type":"extension_ui_request","id":"direct","method":"select",
            "approval":true,"toolCallId":"bash-1","title":"Allow tool: bash\nCommand: echo hi",
            "options":["Approve","Deny"]});
        let direct = mapper.map(&select)[0]["request"].clone();
        assert_eq!(direct["metadata"]["turnId"], "this-turn");
        assert_eq!(direct["metadata"]["toolCallId"], "bash-1");
        assert!(direct["metadata"].get("parentToolCallId").is_none());
        select["id"] = json!("nested");
        select["toolCallId"] = json!("inner");
        select["parentToolCallId"] = json!("cell");
        let nested = mapper.map(&select)[0]["request"].clone();
        assert_eq!(nested["metadata"]["toolCallId"], "inner");
        assert_eq!(nested["metadata"]["parentToolCallId"], "cell");
        assert_eq!(mapper.pending_permissions(), [direct.clone(), nested]);
        assert_eq!(
            mapper
                .permission_response("nested", &json!({"behavior":"deny"}))
                .unwrap(),
            json!({"type":"extension_ui_response","id":"nested","value":"Deny"})
        );
        assert_eq!(mapper.pending_permissions(), [direct]);

        select["id"] = json!("question");
        select["title"] = json!("Choose a display");
        select["options"] = json!(["Wide", "Narrow"]);
        let question = &mapper.map(&select)[0]["request"];
        assert_eq!(question["kind"], "question");
        assert!(question["metadata"].get("toolCallId").is_none());
    }

    #[test]
    fn omp_approval_offers_session_and_grant_choices_and_any_tool() {
        let mut mapper = Mapper::new("omp", "omp");
        // OMP's always-ask prompt adds a session-wide choice.
        let events = mapper.map(
            &json!({"type":"extension_ui_request","id":"w","method":"select",
            "title":"Allow tool: write\nPath: created.txt\nContent:\ncreated by e2e\n",
            "options":["Approve","Approve write for this session","Deny"]}),
        );
        let request = &events[0]["request"];
        assert_eq!(request["kind"], "tool");
        assert_eq!(request["detail"]["filePath"], "created.txt");
        let labels: Vec<_> = request["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["label"].clone())
            .collect();
        assert_eq!(
            labels,
            [
                json!("Deny"),
                json!("Approve"),
                json!("Approve write for this session")
            ]
        );
        assert_eq!(
            mapper
                .permission_response(
                    "w",
                    &json!({"behavior":"allow","selectedActionId":"approve_session"})
                )
                .unwrap()["value"],
            "Approve write for this session"
        );
        // A bare allow approves this call only; grants keep OMP's labels; any tool is a tool card.
        let events = mapper.map(&json!({"type":"extension_ui_request","id":"g","method":"select",
            "title":"Allow tool: grep\nPattern: todo","options":["Approve File","Always Approve File","Approve Once","Deny"]}));
        assert_eq!(events[0]["request"]["kind"], "tool");
        assert_eq!(events[0]["request"]["detail"]["type"], "plain_text");
        assert_eq!(
            mapper
                .permission_response("g", &json!({"behavior":"allow"}))
                .unwrap()["value"],
            "Approve Once"
        );
        let events = mapper.map(&json!({"type":"extension_ui_request","id":"d","method":"select",
            "title":"Allow tool: bash\nCommand: ls","options":["Approve","Approve bash for this session","Deny"]}));
        assert_eq!(events[0]["request"]["detail"]["command"], "ls");
        assert_eq!(
            mapper
                .permission_response("d", &json!({"behavior":"deny"}))
                .unwrap()["value"],
            "Deny"
        );
        // Other selects that merely start with Approve stay questions.
        let events = mapper.map(
            &json!({"type":"extension_ui_request","id":"r","method":"select",
            "title":"Review plan","options":["Approve","Revise","Abort"]}),
        );
        assert_ne!(events[0]["request"]["kind"], "tool");
    }

    #[test]
    fn omp_approval_preserves_guidance_and_keeps_single_target_details_structured() {
        let mut mapper = Mapper::new("omp", "omp");
        let bash_body = "Origin: local tool\nReason: command matched an approval policy\nReview the command before proceeding.\nCommand: printf '%s\\n' hello\nprintf '%s\\n' world";
        let events = mapper.map(&json!({
            "type":"extension_ui_request","id":"bash","method":"select",
            "title":format!("Allow tool: bash\n{bash_body}"),"options":["Approve","Deny"],
        }));
        let request = &events[0]["request"];
        assert_eq!(request["description"], bash_body);
        assert_eq!(
            request["detail"],
            json!({"type":"shell","command":"printf '%s\\n' hello\nprintf '%s\\n' world"})
        );

        let edit_body = "Reason: target not yet approved\nFile: /work/src/a.txt\nFolder: /work/src — 2 entries (0 folders, 2 files)\n  - a.txt\n  - b.txt";
        let options = [
            "Approve Directory: /work/src",
            "Approve File",
            "Always Approve Directory: /work/src",
            "Always Approve File",
            "Approve Once",
            "Deny",
        ];
        let events = mapper.map(&json!({
            "type":"extension_ui_request","id":"edit","method":"select","approval":true,
            "title":format!("Allow tool: edit\n{edit_body}"),"options":options,
        }));
        let request = &events[0]["request"];
        assert_eq!(request["description"], edit_body);
        assert_eq!(
            request["detail"],
            json!({"type":"edit","filePath":"/work/src/a.txt"})
        );

        let header = "Reason: target not yet approved\nPath: /work/src/a.txt";
        let content = "Keep these rows in the file preview:\nFolder: /example\nReason: file data\n";
        let footer = "Folder: /work/src — 1 entry (0 folders, 1 file)\n  - a.txt";
        let events = mapper.map(&json!({
            "type":"extension_ui_request","id":"write","method":"select","approval":true,
            "title":format!("Allow tool: write\n{header}\nContent:\n{content}\n{footer}"),"options":options,
        }));
        let request = &events[0]["request"];
        assert_eq!(request["description"], format!("{header}\n{footer}"));
        assert_eq!(
            request["detail"],
            json!({"type":"write","filePath":"/work/src/a.txt","content":content})
        );
        assert!(request["metadata"]["toolArgs"].get("content").is_none());

        let events = mapper.map(&json!({
            "type":"extension_ui_request","id":"ordinary-write","method":"select",
            "title":format!("Allow tool: write\nPath: a.txt\nContent:\n{content}"),"options":["Approve","Deny"],
        }));
        assert_eq!(events[0]["request"]["description"], "Path: a.txt");
        assert_eq!(events[0]["request"]["detail"]["content"], content);

        for (name, body) in [
            ("edit", "Reason: restricted folder\nFile: a\nMove: a → b"),
            (
                "computer",
                "Action: click\nProvider safety checks:\n1. Confirm this action",
            ),
            (
                "mcp__local__save",
                "Origin: MCP server tool\nReason: review\nPath: app.txt",
            ),
        ] {
            let events = mapper.map(&json!({"type":"extension_ui_request","id":name,
                "method":"select","approval":true,"title":format!("Allow tool: {name}\n{body}"),
                "options":["Approve","Deny"]}));
            assert_eq!(events[0]["request"]["description"], body);
        }
    }

    #[test]
    fn omp_approval_rejects_invalid_actions_without_consuming_the_prompt() {
        let mut mapper = Mapper::new("omp", "omp");
        let directory = "/work/build for this session";
        let ask = json!({
            "type":"extension_ui_request","id":"grant","method":"select","approval":true,
            "title":format!("Allow tool: edit\nFile: {directory}/a.txt\nFolder: {directory}"),
            "options":[format!("Approve Directory: {directory}"),"Approve File",
                format!("Always Approve Directory: {directory}"),"Always Approve File","Approve Once","Deny"],
        });
        let events = mapper.map(&ask);
        let request = &events[0]["request"];
        let actions = request["actions"].as_array().unwrap();
        let ids: HashSet<_> = actions.iter().map(|a| a["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), actions.len());
        let labels: Vec<&Value> = actions.iter().map(|a| &a["label"]).collect();
        let options = ask["options"].as_array().unwrap();
        assert_eq!(
            labels,
            [
                &options[5],
                &options[4],
                &options[0],
                &options[1],
                &options[2],
                &options[3]
            ]
        );

        for bad in [
            json!({"behavior":"allow","selectedActionId":"missing"}),
            json!({"behavior":"allow","selectedActionId":"approve_session"}),
            json!({"behavior":"allow","selectedActionId":"deny"}),
            json!({"behavior":"allow","selectedActionId":null}),
            json!({"behavior":"deny","selectedActionId":actions[2]["id"]}),
            json!({"behavior":"deny","selectedActionId":"missing"}),
        ] {
            assert!(mapper.permission_response("grant", &bad).is_err(), "{bad}");
            assert_eq!(mapper.pending_permissions(), vec![request.clone()]);
            assert!(mapper.drain_responses().is_empty());
        }

        for (index, action) in actions.iter().enumerate() {
            if index != 0 {
                mapper.map(&ask);
            }
            let response = json!({"behavior":action["behavior"],"selectedActionId":action["id"]});
            let reply = mapper.permission_response("grant", &response).unwrap();
            assert_eq!(
                reply,
                json!({"type":"extension_ui_response","id":"grant","value":action["label"]})
            );
            assert!(mapper.pending_permissions().is_empty());
        }
    }

    #[test]
    fn omp_approval_names_every_edited_file_and_follows_omp_marker() {
        let mut mapper = Mapper::new("omp", "omp");
        let mut ask = |id: &str, title: &str, options: Value, marked: bool| {
            let mut frame = json!({"type":"extension_ui_request","id":id,"method":"select",
                "title":title,"options":options});
            if marked {
                frame["approval"] = json!(true);
            }
            mapper.map(&frame)[0]["request"].clone()
        };
        let session = json!(["Approve", "Approve edit for this session", "Deny"]);
        // OMP 19.5.1's own request for one call that edits two files, and 19.5.0's unmarked one.
        for (id, marked) in [("marked", true), ("unmarked", false)] {
            let request = ask(
                id,
                "Allow tool: edit\nFile: a.txt\nFile: b.txt",
                session.clone(),
                marked,
            );
            assert_eq!(request["kind"], "tool");
            assert_eq!(request["description"], "File: a.txt, File: b.txt");
            assert_eq!(
                request["detail"],
                json!({"type":"plain_text","label":"edit","text":"File: a.txt\nFile: b.txt"})
            );
        }
        let request = ask(
            "moved",
            "Allow tool: edit\nFile: a.txt\nMove: a.txt → c.txt",
            session.clone(),
            true,
        );
        assert_eq!(request["description"], "File: a.txt, Move: a.txt → c.txt");
        let request = ask(
            "single",
            "Allow tool: edit\nFile: a.txt",
            session.clone(),
            true,
        );
        assert_eq!(request["detail"], json!({"type":"edit","filePath":"a.txt"}));
        // A marked request without the rows Passession knows is still an approval, not a question.
        let request = ask("bare", "Allow tool: edit", session.clone(), true);
        assert_eq!(request["kind"], "tool");
        assert_eq!(request["actions"][1]["label"], "Approve");
        assert_ne!(
            ask("old", "Allow tool: edit", session, false)["kind"],
            "tool"
        );
        // The marker alone does not say what an extension's own choices mean.
        let request = ask("extension", "Deploy now?", json!(["Approve", "Deny"]), true);
        assert_ne!(request["kind"], "tool");
        // Beside grants a plain "Approve" is a grant: a bare allow approves this call only.
        let request = ask(
            "grant",
            "Allow tool: fetch\nURL: https://example.com",
            json!(["Approve", "Always Approve", "Approve Once", "Deny"]),
            true,
        );
        let labels: Vec<_> = request["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|action| action["label"].clone())
            .collect();
        assert_eq!(
            labels,
            [
                json!("Deny"),
                json!("Approve Once"),
                json!("Approve"),
                json!("Always Approve")
            ]
        );
        assert_eq!(
            mapper
                .permission_response("grant", &json!({"behavior":"allow"}))
                .unwrap()["value"],
            "Approve Once"
        );
    }

    #[test]
    fn omp_queue_report_names_the_client_message_of_each_queued_text() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.queue_client_message("first", Some("c1"));
        mapper.queue_client_message("same", Some("c2"));
        mapper.queue_client_message("same", Some("c3"));
        let events = mapper.map(&json!({"type":"queue_update","liveSteered":0,
            "steering":["same","first"],"followUp":["same","typed in the OMP TUI"]}));
        let queued = json!({"type":"provider_queue_changed","provider":"omp","messages":[
            {"text":"same","clientMessageId":"c2"},
            {"text":"first","clientMessageId":"c1"},
            {"text":"same","clientMessageId":"c3"},
            {"text":"typed in the OMP TUI"}
        ]});
        assert_eq!(events, vec![queued]);
    }

    #[test]
    fn omp_live_and_replayed_user_turns_share_identity_without_using_stream_ids() {
        let mut live = Mapper::new("omp", "custom-omp");
        let mut replay = Mapper::new("omp", "custom-omp");
        let mut ids = HashSet::new();
        for timestamp in [1712345678000_u64, 1712345678001] {
            let message = json!({"role":"user","content":[{"type":"text","text":"repeat"}],"timestamp":timestamp});
            let row =
                live.map(&json!({"type":"message_end","messageId":"stream-1","message":message}));
            let stored = replay.replay_message(&message, Some("journal-id"));
            assert_eq!(stored[0]["item"]["messageId"], "journal-id");
            assert_eq!(row[0]["item"]["messageId"], stored[0]["providerMessageId"]);
            assert!(ids.insert(row[0]["item"]["messageId"].as_str().unwrap().to_owned()));
        }
    }

    #[test]
    fn omp_user_locator_survives_image_externalization_and_distinguishes_images() {
        let locate = |data: &str| {
            omp_user_locator(&json!({"role":"user","timestamp":123,
            "content":[{"type":"image","mimeType":"image/png","data":data}]}))
            .unwrap()
        };
        assert_eq!(
            locate("YWJj"),
            locate("blob:sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_ne!(locate("YWJj"), locate("YWJk"));
    }

    #[test]
    fn omp_user_steer_echo_never_consumes_an_identical_pending_initial_prompt() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.begin_turn("turn");
        mapper.queue_client_message("same", Some("initial"));
        mapper.queue_client_message("same", Some("steer"));
        for (steering, id) in [(true, "steer"), (false, "initial")] {
            let events = mapper.map(&json!({"type":"message_end","message":{
                "role":"user","content":"same","steering":steering
            }}));
            assert_eq!(events[0]["item"]["clientMessageId"], id);
        }
    }

    #[test]
    fn omp_queue_edits_and_unrelated_native_input_keep_submission_ids_on_the_right_echo() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.begin_turn("t");
        mapper.queue_client_message("initial", Some("first"));
        mapper.queue_client_message("initial", Some("later"));
        let queue = mapper.map(&json!({"type":"queue_update","steering":["initial"]}));
        assert_eq!(queue[0]["messages"][0]["clientMessageId"], "later");
        let user =
            |text: &str| json!({"type":"message_end","message":{"role":"user","content":text}});
        assert_eq!(
            mapper.map(&user("expanded initial"))[0]["item"]["clientMessageId"],
            "first"
        );
        mapper.remove_omp_steer("initial");
        mapper.queue_client_message("one", Some("c1"));
        mapper.queue_client_message("two", Some("c2"));
        assert!(
            mapper.map(&user("a native follow-up"))[0]["item"]
                .get("clientMessageId")
                .is_none()
        );
        assert_eq!(mapper.map(&user("two"))[0]["item"]["clientMessageId"], "c2");
        assert_eq!(mapper.map(&user("one"))[0]["item"]["clientMessageId"], "c1");
        mapper.queue_client_message("", Some("img"));
        let image = mapper.map(&json!({"type":"message_end","message":{"role":"user",
            "content":[{"type":"image","mimeType":"image/png","data":"AQ=="}]}}));
        assert_eq!(image[0]["item"]["text"], "[Image]");
        assert_eq!(image[0]["item"]["clientMessageId"], "img");
    }

    #[test]
    fn rpiv_permission_can_be_answered_before_native_dialog() {
        let mut mapper = Mapper::new("pi", "pi");
        let events=mapper.map(&json!({"type":"tool_execution_start","toolCallId":"question-tool","toolName":"ask_user_question","args":{"questions":[{"question":"Choose","header":"Choice","options":[{"label":"One","description":"first"},{"label":"Two","description":"second"}]}]}}));
        assert_eq!(events[0]["request"]["id"], "rpiv-question:question-tool");
        assert!(
            mapper
                .permission_response(
                    "rpiv-question:question-tool",
                    &json!({"behavior":"allow","updatedInput":{"answers":{"Choice":"Two"}}})
                )
                .unwrap()
                .is_null()
        );
        assert!(mapper.map(&json!({"type":"extension_ui_request","id":"native","method":"select","options":["1. One — first","2. Two — second","3. Type something."]})).is_empty());
        assert_eq!(
            mapper.drain_responses(),
            vec![json!({"type":"extension_ui_response","id":"native","value":"2. Two — second"})]
        );
    }

    #[test]
    fn omp_editor_projects_prefill_as_an_editable_answer_default() {
        let mut mapper = Mapper::new("omp", "omp");
        let events = mapper.map(&json!({"type":"extension_ui_request","id":"editor",
            "method":"editor","title":"Edit text","prefill":"line one\n  line two"}));
        let question = &events[0]["request"]["input"]["questions"][0];
        assert_eq!(question["defaultText"], "line one\n  line two");
        assert!(question.get("placeholder").is_none());
    }

    #[test]
    fn pi_settled_defers_completion_and_keeps_public_provider() {
        let mut mapper = Mapper::new("pi", "custom");
        mapper.begin_turn("a");
        assert!(
            mapper
                .map(&json!({"type":"agent_end","willRetry":false,"messages":[]}))
                .is_empty()
        );
        assert_eq!(
            mapper.map(&json!({"type":"agent_settled"})),
            vec![json!({"type":"turn_completed","provider":"custom","turnId":"a"})]
        );
        assert_eq!(mapper.active_turn_id(), None);
    }

    #[test]
    fn gotgenes_remaps_native_agent_and_discovers_child_transcript() {
        let mut mapper = Mapper::new("pi", "pi");
        mapper.map(&json!({"type":"tool_execution_start","toolCallId":"spawn","toolName":"subagent","args":{"subagent_type":"reviewer","prompt":"Review"}}));
        let events=mapper.map(&json!({"type":"tool_execution_end","toolCallId":"spawn","toolName":"subagent","result":{"content":[{"type":"text","text":"Output file: /tmp/reviewer.jsonl"}],"details":{"agentId":"native-child","status":"running"}}}));
        assert!(events.iter().any(|e| e["type"] == "provider_subagent"
            && e["event"]["id"] == "spawn"
            && e["event"]["status"] == "running"
            && e["event"]["source"]["file"] == "/tmp/reviewer.jsonl"));
        assert_eq!(
            mapper.drain_child_sessions(),
            vec![json!({"id":"spawn","file":"/tmp/reviewer.jsonl"})]
        );
        let events=mapper.map(&json!({"type":"message_end","message":{"role":"custom","customType":"subagent-notification","display":false,"details":{"id":"native-child","status":"completed"}}}));
        assert_eq!(events[0]["event"]["status"], "completed");
    }
}

#[cfg(test)]
mod native_turn_tests {
    use super::*;

    #[test]
    fn omp_native_handoff_turn_completes_without_psess_turn_id() {
        let mut mapper = Mapper::new("omp", "work-omp");
        mapper.map(&json!({"type":"agent_start","sessionId":"native-session"}));
        assert_eq!(
            mapper.map(&json!({"type":"turn_start"})),
            vec![json!({"type":"turn_started","provider":"work-omp"})]
        );
        let events=mapper.map(&json!({"type":"agent_end","messages":[{"role":"assistant","content":[],"stopReason":"stop"}]}));
        assert_eq!(
            events,
            vec![json!({"type":"turn_completed","provider":"work-omp"})]
        );
        assert!(
            mapper
                .map(&json!({"type":"agent_end","messages":[]}))
                .is_empty()
        );
    }
    #[test]
    fn omp_auto_and_max_thinking_and_auto_compaction_outcomes_reach_the_app() {
        let mut omp = Mapper::new("omp", "omp");
        for (change, expected) in [
            (
                json!({"configured":"auto","thinkingLevel":"medium"}),
                json!("auto"),
            ),
            (
                json!({"configured":"auto","thinkingLevel":"high","resolved":"high"}),
                json!("auto"),
            ),
            (json!({"thinkingLevel":"high"}), json!("high")),
            (json!({"thinkingLevel":"max"}), json!("max")),
            (json!({"thinkingLevel":"persistent"}), json!("persistent")),
            (
                json!({"thinkingLevel":"future-effort"}),
                json!("future-effort"),
            ),
            (json!({}), Value::Null),
        ] {
            let mut frame = change;
            frame["type"] = json!("thinking_level_changed");
            let events = omp.map(&frame);
            assert_eq!(events[0]["thinkingOptionId"], expected);
        }
        let pi =
            Mapper::new("pi", "pi").map(&json!({"type":"thinking_level_changed","level":"high"}));
        assert_eq!(pi[0]["thinkingOptionId"], "high");
        // Pi has no automatic level.
        assert!(
            Mapper::new("pi", "pi")
                .map(&json!({"type":"thinking_level_changed","level":"auto"}))
                .is_empty()
        );
        let status =
            |frame: Value| Mapper::new("omp", "omp").map(&frame)[0]["item"]["status"].clone();
        assert_eq!(
            status(
                json!({"type":"auto_compaction_end","aborted":false,"willRetry":false,"errorMessage":"summary failed"})
            ),
            "failed"
        );
        assert_eq!(
            status(json!({"type":"auto_compaction_end","aborted":true,"willRetry":false})),
            "failed"
        );
        assert_eq!(
            status(
                json!({"type":"auto_compaction_end","skipped":true,"aborted":false,"errorMessage":"falling back to full context"})
            ),
            "skipped"
        );
        assert_eq!(
            status(
                json!({"type":"auto_compaction_end","aborted":false,"willRetry":false,"result":{"tokensBefore":9000}})
            ),
            "completed"
        );
    }
    #[test]
    fn omp_manual_and_handoff_compactions_show_their_outcome_and_reason() {
        let mut omp = Mapper::new("omp", "omp");
        let items = |events: Vec<Value>| -> Vec<Value> {
            events
                .into_iter()
                .map(|event| event["item"].clone())
                .collect()
        };
        let start = items(omp.map(&json!({"type":"manual_compaction_start","mode":"handoff"})));
        assert_eq!(
            start,
            [json!({"type":"compaction","status":"loading","trigger":"handoff"})]
        );
        // The end event omits the mode; the marker keeps the handoff trigger.
        let done = items(
            omp.map(&json!({"type":"manual_compaction_end","aborted":false,
            "result":{"tokensBefore":42000}})),
        );
        assert_eq!(
            done,
            [
                json!({"type":"compaction","status":"completed","trigger":"handoff","preTokens":42000})
            ]
        );
        omp.map(&json!({"type":"manual_compaction_start"}));
        let skipped = items(omp.map(
            &json!({"type":"manual_compaction_end","aborted":false,"skipped":true,
            "errorMessage":"Nothing to compact (session too small)"}),
        ));
        assert_eq!(skipped[0]["status"], "skipped");
        assert_eq!(skipped[0]["trigger"], "manual");
        assert_eq!(
            skipped[1],
            json!({"type":"notification","level":"info","message":"Nothing to compact (session too small)"})
        );
        omp.map(&json!({"type":"manual_compaction_start","mode":"handoff"}));
        let failed = items(
            omp.map(&json!({"type":"manual_compaction_end","aborted":false,
            "errorMessage":"Handoff generation produced an invalid document"})),
        );
        assert_eq!(failed[0]["status"], "failed");
        assert_eq!(failed[1]["level"], "error");
        assert_eq!(
            failed[1]["message"],
            "Compaction failed: Handoff generation produced an invalid document"
        );
        // Auto compaction explains nothing extra; pi frames are untouched.
        assert_eq!(
            omp.map(
                &json!({"type":"auto_compaction_end","skipped":true,"errorMessage":"fallback"})
            )
            .len(),
            1
        );
        assert!(
            Mapper::new("pi", "pi")
                .map(&json!({"type":"manual_compaction_start"}))
                .is_empty()
        );
    }
}
