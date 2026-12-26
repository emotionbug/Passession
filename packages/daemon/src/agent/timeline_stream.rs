use super::{Timeline, limit_item_content, merge_tool_items, now};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;

#[path = "subagent_storage.rs"]
mod persistence;
pub(crate) use persistence::SubagentReplay;
pub use persistence::SubagentStorageUnavailable;

#[derive(Default)]
struct Buffer {
    entries: Vec<Value>,
    tools: HashMap<String, usize>,
    last_flush: Option<u64>,
    deadline: Option<u64>,
}

fn merge_buffered_text(previous: &mut Value, event: &Value) -> bool {
    let ty = event["item"]["type"].as_str();
    if ty != previous["item"]["type"].as_str()
        || previous["item"].get("ompRequest").is_some()
        || event.get("provider") != previous.get("provider")
        || event.get("turnId") != previous.get("turnId")
        || event["item"]["metadata"].get("ompStreamMessageId")
            != previous["item"]["metadata"].get("ompStreamMessageId")
        || (ty != Some("reasoning")
            && event["item"].get("messageId") != previous["item"].get("messageId"))
    {
        return false;
    }
    if let Some(Value::String(text)) = previous["item"].get_mut("text") {
        text.push_str(event["item"]["text"].as_str().unwrap_or(""));
    }
    if let Some(request) = event["item"].get("ompRequest") {
        previous["item"]["ompRequest"] = request.clone();
    }
    true
}

/// Clock-driven coalescer. The manager schedules `flush_due` at `next_deadline`.
/// Times are monotonic milliseconds; emitted values retain provider/turn metadata.
pub struct StreamCoalescer {
    buffers: HashMap<String, Buffer>,
    window_ms: u64,
}
impl Default for StreamCoalescer {
    fn default() -> Self {
        Self::new(60)
    }
}
impl StreamCoalescer {
    pub fn new(window_ms: u64) -> Self {
        Self {
            buffers: HashMap::new(),
            window_ms,
        }
    }
    pub fn handle(&mut self, agent_id: &str, event: &Value, now_ms: u64) -> Option<Vec<Value>> {
        if event["type"] != "timeline"
            || !matches!(
                event["item"]["type"].as_str(),
                Some("assistant_message" | "reasoning" | "tool_call")
            )
        {
            return None;
        }
        let tool = event["item"]["type"] == "tool_call";
        if !tool && event["item"]["text"] == "" && event["item"].get("ompRequest").is_none() {
            return Some(vec![]);
        }
        let buffer = match self.buffers.get_mut(agent_id) {
            Some(buffer) => buffer,
            None => self.buffers.entry(agent_id.into()).or_default(),
        };
        if tool {
            let index = super::identity(event)
                .map(|id| *buffer.tools.entry(id).or_insert(buffer.entries.len()));
            if let Some(previous) = index.and_then(|i| buffer.entries.get_mut(i)) {
                let mut entry = event.clone();
                merge_tool_items(&mut previous["item"], entry["item"].take());
                entry["item"] = previous["item"].take();
                *previous = entry;
            } else {
                buffer.entries.push(event.clone());
            }
        } else if !buffer
            .entries
            .last_mut()
            .is_some_and(|previous| merge_buffered_text(previous, event))
        {
            buffer.entries.push(event.clone());
        }
        let terminal = tool
            && matches!(
                event["item"]["status"].as_str(),
                Some("completed" | "failed" | "canceled")
            );
        if terminal
            || (buffer.deadline.is_none()
                && buffer
                    .last_flush
                    .is_none_or(|last| now_ms.saturating_sub(last) >= self.window_ms))
        {
            return Some(self.flush_for(agent_id, now_ms));
        }
        if buffer.deadline.is_none() {
            buffer.deadline = Some(now_ms.saturating_add(self.window_ms));
        }
        Some(vec![])
    }
    pub fn next_deadline(&self) -> Option<u64> {
        self.buffers.values().filter_map(|b| b.deadline).min()
    }
    pub fn flush_for(&mut self, agent_id: &str, now_ms: u64) -> Vec<Value> {
        let Some(buffer) = self.buffers.get_mut(agent_id) else {
            return vec![];
        };
        buffer.deadline = None;
        if buffer.entries.is_empty() {
            return vec![];
        }
        buffer.last_flush = Some(now_ms);
        buffer.tools.clear();
        let mut output = std::mem::take(&mut buffer.entries);
        for entry in &mut output {
            entry
                .as_object_mut()
                .expect("timeline event")
                .remove("type");
            entry["agentId"] = json!(agent_id);
        }
        output
    }
    pub fn flush_due(&mut self, now_ms: u64) -> Vec<Value> {
        let ids: Vec<String> = self
            .buffers
            .iter()
            .filter(|(_, b)| b.deadline.is_some_and(|d| d <= now_ms))
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .flat_map(|id| self.flush_for(&id, now_ms))
            .collect()
    }
    pub fn flush_all(&mut self, now_ms: u64) -> Vec<Value> {
        let ids: Vec<String> = self.buffers.keys().cloned().collect();
        ids.into_iter()
            .flat_map(|id| self.flush_for(&id, now_ms))
            .collect()
    }
}

/// Client-facing descriptor. `source` is the provider's opaque locator for the
/// child's native body; it stays inside the daemon.
pub fn public_subagent(mut descriptor: Value) -> Value {
    if let Some(fields) = descriptor.as_object_mut() {
        fields.remove("source");
    }
    descriptor
}

fn subagent_replacement(parent: &str, provider: &str, id: &str, timeline: &Timeline) -> Value {
    // Existing child timeline consumers refetch on the changed epoch.
    timeline.rows.last().map_or(Value::Null, |row| {
        json!({"type":"timeline","parentAgentId":parent,"subagentId":id,
            "provider":provider,"row":row,"epoch":timeline.epoch()})
    })
}

const DESCRIPTOR_FIELDS: [&str; 7] = [
    "title",
    "description",
    "toolCallId",
    "cwd",
    "subtitle",
    "parentSubagentId",
    "source",
];

/// Descriptors of loaded parents and hydrated child timelines. Persisted
/// (cataloged) children hydrate lazily and are evicted under bounded residency;
/// memory-only parents keep every timeline, as they have no other copy.
#[derive(Default)]
pub struct SubagentStore {
    descriptors: HashMap<String, Vec<Value>>,
    timelines: HashMap<(String, String), Timeline>,
    catalogs: HashMap<String, persistence::Catalog>,
    open_catalogs: std::collections::HashSet<String>,
    /// Parents whose catalog could not be indexed, with the recorded reason.
    unavailable: HashMap<String, String>,
    residency: persistence::Residency,
}
impl SubagentStore {
    pub fn apply(&mut self, parent_id: &str, provider: &str, event: &Value) -> Result<Value> {
        let id = event["id"]
            .as_str()
            .context("Provider subagent event missing id")?;
        let key = (parent_id.to_owned(), id.to_owned());
        match event["type"].as_str() {
            Some("remove") => {
                if let Some(descriptors) = self.descriptors.get_mut(parent_id) {
                    descriptors.retain(|descriptor| descriptor["id"] != id);
                }
                self.timelines.remove(&key);
                Ok(json!({"type":"remove","parentAgentId":parent_id,"subagentId":id}))
            }
            Some("timeline") => {
                let timeline = self.timelines.entry(key).or_default();
                let row = timeline.append(limit_item_content(event["item"].clone()), event);
                Ok(
                    json!({"type":"timeline","parentAgentId":parent_id,"subagentId":id,"provider":provider,"row":row,"epoch":timeline.epoch()}),
                )
            }
            Some("codex_moderation") => {
                let timeline = self.timelines.entry(key).or_default();
                if timeline.reconcile_message(event, None)?.is_none() {
                    return Ok(Value::Null);
                }
                Ok(subagent_replacement(parent_id, provider, id, timeline))
            }
            Some("upsert") => {
                let Some(descriptor) =
                    self.changed_descriptor(parent_id, provider, id, event, true)
                else {
                    return Ok(Value::Null);
                };
                self.timelines.entry(key).or_default();
                self.store_descriptor(descriptor.clone());
                Ok(json!({"type":"upsert","subagent":descriptor}))
            }
            _ => bail!("Unknown provider subagent event"),
        }
    }
    /// The wall-clock timestamp is assigned only for a real change. A provider
    /// repeating the same patch (or only its timestamp) isn't new activity.
    fn changed_descriptor(
        &self,
        parent_id: &str,
        provider: &str,
        id: &str,
        event: &Value,
        live: bool,
    ) -> Option<Value> {
        let previous = self.get(parent_id, id);
        let previous_status = previous
            .and_then(|p| p.get("status"))
            .filter(|status| !status.is_null());
        let mut status = event.get("status").filter(|status| !status.is_null());
        // History can end at the launch receipt even when live delivery already
        // recorded the end of this same run.
        if !live
            && (status.is_some_and(|status| status == "running") || event["runUnobserved"] == true)
            && previous_status.is_some_and(|status| {
                matches!(status.as_str(), Some("completed" | "failed" | "canceled"))
            })
            && previous.is_some_and(|p| {
                event
                    .get("toolCallId")
                    .is_none_or(|owner| owner == &p["toolCallId"])
            })
        {
            status = None;
        }
        let status = status.or(previous_status);
        if previous.is_some_and(|p| {
            p["provider"] == provider
                && status.is_none_or(|status| status == &p["status"])
                && DESCRIPTOR_FIELDS
                    .iter()
                    .all(|&field| event.get(field).is_none_or(|value| value == &p[field]))
        }) {
            return None;
        }
        let timestamp = event["timestamp"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(now);
        let mut descriptor = json!({"id":id,"parentAgentId":parent_id,"provider":provider,
            "status":status.cloned().unwrap_or(json!("running")),
            "createdAt":previous.and_then(|p|p.get("createdAt")).cloned().unwrap_or(json!(timestamp)),"updatedAt":timestamp});
        for field in DESCRIPTOR_FIELDS {
            descriptor[field] = event
                .get(field)
                .or_else(|| previous.and_then(|p| p.get(field)))
                .cloned()
                .unwrap_or(Value::Null);
        }
        Some(descriptor)
    }
    fn store_descriptor(&mut self, descriptor: Value) {
        let parent = descriptor["parentAgentId"]
            .as_str()
            .expect("subagent parent identity");
        let descriptors = self.descriptors.entry(parent.to_owned()).or_default();
        match descriptors
            .iter()
            .position(|previous| previous["id"] == descriptor["id"])
        {
            Some(index) => descriptors[index] = descriptor,
            None => descriptors.push(descriptor),
        }
    }
    pub fn list(&self, parent_id: &str) -> Vec<Value> {
        self.list_for_view(parent_id, None)
    }
    fn list_for_view(&self, parent_id: &str, view: Option<&str>) -> Vec<Value> {
        let mut result: Vec<_> = self
            .descriptors
            .get(parent_id)
            .into_iter()
            .flatten()
            .filter(|child| {
                view.is_none_or(|id| child["id"] == id || child["parentSubagentId"] == id)
            })
            .cloned()
            .collect();
        result.sort_by(|a, b| a["createdAt"].as_str().cmp(&b["createdAt"].as_str()));
        result
    }
    pub fn get(&self, parent_id: &str, id: &str) -> Option<&Value> {
        self.descriptors
            .get(parent_id)?
            .iter()
            .find(|descriptor| descriptor["id"] == id)
    }
    pub fn fetch_timeline(&self, parent_id: &str, id: &str, options: &Value) -> Result<Value> {
        Ok(self
            .timelines
            .get(&(parent_id.into(), id.into()))
            .with_context(|| format!("Unknown agent '{parent_id}\0{id}'"))?
            .fetch(options))
    }
    pub fn delete_parent(&mut self, parent_id: &str) -> Vec<Value> {
        let ids = self
            .descriptors
            .remove(parent_id)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|descriptor| descriptor["id"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        self.open_catalogs.remove(parent_id);
        self.timelines.retain(|(parent, _), _| parent != parent_id);
        self.catalogs.remove(parent_id);
        self.unavailable.remove(parent_id);
        self.residency.forget_parent(parent_id);
        ids.into_iter()
            .map(|id| json!({"type":"remove","parentAgentId":parent_id,"subagentId":id}))
            .collect()
    }
}

#[cfg(test)]
mod message_identity_tests {
    use super::*;

    #[test]
    fn omp_request_empty_suffix_closes_buffered_and_published_text_once() {
        let event = |text| {
            json!({"type":"timeline","provider":"omp","turnId":"turn",
            "item":{"type":"assistant_message","messageId":"one","text":text}})
        };
        for buffered in [true, false] {
            let mut coalescer = StreamCoalescer::default();
            let mut rows = coalescer.handle("a", &event("first"), 0).unwrap();
            if buffered {
                coalescer.handle("a", &event(" second"), 1);
            }
            let mut end = event("");
            end["item"]["ompRequest"] = json!({"totalTokens":10});
            coalescer.handle("a", &end, 2);
            rows.extend(coalescer.flush_due(62));
            let mut timeline = Timeline::new();
            for row in rows {
                timeline.append(row["item"].clone(), &row);
            }
            let items = timeline.items();
            assert_eq!(items.len(), 1);
            assert_eq!(
                items[0]["text"],
                if buffered { "first second" } else { "first" }
            );
            assert_eq!(items[0]["ompRequest"]["totalTokens"], 10);
        }
    }

    #[test]
    fn omp_request_tool_updates_do_not_cross_turns_in_one_flush() {
        let mut coalescer = StreamCoalescer::default();
        let tool = |turn, status| {
            json!({"type":"timeline","provider":"omp","turnId":turn,
                "item":{"type":"tool_call","callId":"same","status":status}})
        };
        coalescer.handle("agent", &tool("first", "running"), 0);
        let mut first = tool("first", "running");
        first["item"]["ompRequest"] = json!({"totalTokens":11});
        coalescer.handle("agent", &first, 1);
        let mut next = tool("second", "running");
        next["item"]["ompRequest"] = json!({"totalTokens":33});
        coalescer.handle("agent", &next, 2);
        let rows = coalescer
            .handle("agent", &tool("first", "completed"), 3)
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["turnId"], "first");
        assert_eq!(rows[0]["item"]["status"], "completed");
        assert_eq!(rows[0]["item"]["ompRequest"]["totalTokens"], 11);
        assert_eq!(rows[1]["turnId"], "second");
        assert_eq!(rows[1]["item"]["status"], "running");
        assert_eq!(rows[1]["item"]["ompRequest"]["totalTokens"], 33);
    }

    #[test]
    fn coalescer_keeps_distinct_omp_reasoning_messages_repairable() {
        let event = |id, text| {
            json!({"type":"timeline","provider":"omp","turnId":"turn",
            "item":{"type":"reasoning","text":text,"metadata":{"ompStreamMessageId":id}}})
        };
        let mut coalescer = StreamCoalescer::default();
        coalescer.handle("agent", &event("first", "leading"), 0);
        coalescer.handle("agent", &event("first", " A"), 1);
        coalescer.handle("agent", &event("second", " B"), 2);
        coalescer.handle("agent", &event("second", " C"), 3);
        let rows = coalescer.flush_due(61);
        assert_eq!(
            rows.iter()
                .map(|row| row["item"]["text"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [" A", " B C"]
        );
        assert_eq!(rows[0]["item"]["metadata"]["ompStreamMessageId"], "first");
        assert_eq!(rows[1]["item"]["metadata"]["ompStreamMessageId"], "second");
    }
}
