//! OMP message updates use RPC message IDs, not the response ID learned at message_end.
use super::{array, first, string};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Streams {
    messages: HashMap<String, Message>,
    // Older OMP sends no RPC message ID and has only one foreground message.
    anonymous: Option<Message>,
    // A tool-only response ends before dispatch; just one of its calls owns the request.
    tool_requests: HashMap<String, ToolRequest>,
}

/// The call that hosts a tool-only response's usage until OMP starts it.
pub(super) struct ToolRequest {
    pub(super) name: String,
    pub(super) args: Value,
    pub(super) facts: Value,
}

struct Message {
    id: String,
    blocks: BTreeMap<usize, Block>,
    // A lower bound for the next drain: all earlier blocks are settled. A late
    // update can insert a block into a hole or reopen a previously settled one.
    first_pending: Option<usize>,
    last_emitted: Option<usize>,
    // Conflicts are sticky until the full authoritative body replaces the stream.
    conflicts: BTreeMap<usize, Value>,
}

#[derive(Default)]
struct Block {
    text: String,
    thinking: bool,
    emitted: usize,
    // Publishable byte end without authority, never below `emitted`.
    speculative_end: usize,
    closed: bool,
    authoritative: bool,
}

impl Message {
    fn new(message: &Value) -> Self {
        Self {
            id: first(&[&message["responseId"]])
                .map(str::to_owned)
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            blocks: BTreeMap::new(),
            first_pending: None,
            last_emitted: None,
            conflicts: BTreeMap::new(),
        }
    }

    fn append(&mut self, index: usize, thinking: bool, text: &str) -> Vec<Value> {
        if text.is_empty() {
            return Vec::new();
        }
        let later_emitted = self.later_emitted(index);
        let block = self.blocks.entry(index).or_default();
        if later_emitted || (!block.text.is_empty() && block.thinking != thinking) {
            let reason = if later_emitted {
                "append_after_later_block"
            } else {
                "block_type_changed"
            };
            block.record_conflict(&mut self.conflicts, &self.id, index, reason, None);
            return Vec::new();
        }
        block.thinking = thinking;
        block.push_text(text);
        block.authoritative = false;
        let has_suffix = block.speculative_end > block.emitted;
        self.note_pending(index);
        if !has_suffix {
            return Vec::new();
        }
        self.drain()
    }

    fn later_emitted(&self, index: usize) -> bool {
        self.last_emitted.is_some_and(|last| last > index)
    }

    fn note_pending(&mut self, index: usize) {
        if self.first_pending.is_none_or(|first| index < first) {
            self.first_pending = Some(index);
        }
    }

    fn drain(&mut self) -> Vec<Value> {
        // A contradictory speculative prefix cannot be repaired by appending.
        // Freeze this message until its complete authoritative body can replace it.
        if !self.conflicts.is_empty() {
            return Vec::new();
        }
        let Some(first) = self.first_pending.take() else {
            return Vec::new();
        };
        let mut items = Vec::new();
        for (&index, block) in self.blocks.range_mut(first..) {
            let end = if block.authoritative {
                block.text.len()
            } else {
                block.speculative_end
            };
            if block.emitted < end {
                items.push(text_item(
                    &self.id,
                    block.thinking,
                    &block.text[block.emitted..end],
                ));
                block.emitted = end;
                block.speculative_end = end;
                self.last_emitted = self.last_emitted.max(Some(index));
            }
            // A later content block cannot overtake an unfinished earlier block.
            if block.is_pending() {
                self.first_pending = Some(index);
                break;
            }
        }
        items
    }

    fn reconcile(
        &mut self,
        index: usize,
        thinking: bool,
        text: &str,
        authoritative: bool,
        closed: Option<bool>,
    ) {
        let later_emitted = self.later_emitted(index);
        let block = self.blocks.entry(index).or_default();
        if let Some(closed) = closed {
            block.closed = closed;
        }
        if authoritative {
            let reason = if !text.starts_with(&block.text[..block.emitted]) {
                Some("published_prefix_changed")
            } else if block.emitted != 0 && block.thinking != thinking {
                Some("block_type_changed")
            } else if later_emitted && text.len() != block.emitted {
                Some("later_block_overtaken")
            } else {
                None
            };
            if let Some(reason) = reason {
                block.record_conflict(&mut self.conflicts, &self.id, index, reason, Some(text));
                block.discard_unpublished_text();
                return;
            }
            // Only published bytes constrain reconciliation. Buffered later blocks
            // can still be replaced by their authoritative content without loss.
            block.thinking = thinking;
            block.discard_unpublished_text();
            block.push_text(&text[block.emitted..]);
            block.authoritative = true;
        } else if let Some(suffix) = text.strip_prefix(block.text.as_str())
            && !later_emitted
            && (block.text.is_empty() || block.thinking == thinking)
        {
            block.thinking = thinking;
            block.push_text(suffix);
            if !suffix.is_empty() {
                block.authoritative = false;
            }
        }
        if block.is_pending() {
            self.note_pending(index);
        }
    }

    fn snapshot(&mut self, message: &Value, authoritative: bool) -> Vec<Value> {
        let content = array(&message["content"]);
        for (index, block) in content.iter().enumerate() {
            let (thinking, text) = match string(&block["type"]) {
                "text" => (false, string(&block["text"])),
                "thinking" => (true, string(&block["thinking"])),
                _ => continue,
            };
            self.reconcile(
                index,
                thinking,
                text,
                authoritative,
                Some(authoritative || index + 1 < content.len()),
            );
        }
        if authoritative {
            for (&index, block) in &mut self.blocks {
                // Even a bodyless start can block the drain of later text.
                if content.get(index).is_none_or(|value| {
                    value["type"] != if block.thinking { "thinking" } else { "text" }
                }) {
                    if block.emitted != 0 {
                        block.record_conflict(
                            &mut self.conflicts,
                            &self.id,
                            index,
                            "published_block_missing",
                            None,
                        );
                    }
                    block.discard_unpublished_text();
                    block.closed = true;
                }
            }
        }
        self.drain()
    }
}

fn text_item(id: &str, thinking: bool, text: &str) -> Value {
    let mut item = json!({
        "type": if thinking { "reasoning" } else { "assistant_message" },
        "text": text,
        "metadata": {"ompStreamMessageId": id},
    });
    if !thinking {
        item["messageId"] = json!(id);
    }
    item
}

impl Block {
    fn is_pending(&self) -> bool {
        !self.closed || self.emitted < self.text.len()
    }

    fn push_text(&mut self, text: &str) {
        // A non-whitespace addition makes any earlier separators internal.
        // A whitespace-only addition leaves the old boundary untouched, even
        // if the block had authority while it was buffered.
        let publishable = if self.thinking {
            text.trim_end().len()
        } else {
            text.len()
        };
        if publishable != 0 {
            self.speculative_end = self.text.len() + publishable;
        }
        self.text.push_str(text);
    }

    fn discard_unpublished_text(&mut self) {
        self.text.truncate(self.emitted);
        self.speculative_end = self.emitted;
    }

    fn record_conflict(
        &self,
        conflicts: &mut BTreeMap<usize, Value>,
        message: &str,
        index: usize,
        reason: &'static str,
        authority: Option<&str>,
    ) {
        conflicts.entry(index).or_insert_with(|| {
            let emitted = &self.text[..self.emitted];
            let first_difference = authority.map(|text| {
                emitted
                    .bytes()
                    .zip(text.bytes())
                    .position(|(a, b)| a != b)
                    .unwrap_or(emitted.len().min(text.len()))
            });
            let diagnostic = json!({
                "block": index, "reason": reason, "emittedBytes": self.emitted,
                "authoritativeBytes": authority.map(str::len), "firstDifference": first_difference,
            });
            tracing::warn!(message_id=message, block=index, reason,
                emitted_bytes=self.emitted, authoritative_bytes=?authority.map(str::len),
                first_difference, "OMP stream conflict awaits authoritative message reconciliation");
            diagnostic
        });
    }
}

/// OMP's final AssistantMessage, not session_stats, task rollups or auxiliary model_usage.
fn request_usage(message: &Value) -> Option<Value> {
    if message["model"] == "<synthetic>" {
        return None;
    }
    let mut facts = serde_json::Map::new();
    let number = |v: &Value| v.as_f64().filter(|n| *n >= 0.0);
    let duration = number(&message["duration"]);
    let usage = &message["usage"];
    let measured = usage.is_object() && usage["tokensMissing"] != true;
    for (key, value) in [
        ("durationMs", duration),
        ("ttftMs", number(&message["ttft"])),
        (
            "totalCostUsd",
            number(&usage["cost"]["total"]).filter(|_| measured),
        ),
    ] {
        if let Some(value) = value {
            facts.insert(key.into(), value.into());
        }
    }
    if measured {
        let input = usage["input"].as_u64();
        let output = usage["output"].as_u64();
        let read = usage["cacheRead"].as_u64();
        let write = usage["cacheWrite"].as_u64();
        // Keep cache writes separate from fresh input. Provider orchestration is
        // billed to this request, but is not part of the model's prompt or rate.
        let billed = |tokens: Option<u64>, key: &str| {
            let extra = match usage["orchestration"].get(key) {
                None => 0,
                Some(v) => v.as_u64()?,
            };
            tokens?.checked_add(extra)
        };
        let fresh = billed(input, "input");
        let generated = billed(output, "output");
        let cached = billed(read, "cacheRead");
        let total = usage["totalTokens"].as_u64().or_else(|| {
            fresh?
                .checked_add(generated?)?
                .checked_add(cached?)?
                .checked_add(write?)
        });
        for (key, count) in [
            ("inputTokens", fresh),
            ("outputTokens", generated),
            ("cacheReadTokens", cached),
            ("cacheWriteTokens", write),
            ("totalTokens", total),
        ] {
            if let Some(count) = count {
                facts.insert(key.into(), count.into());
            }
        }
        if let (Some(input), Some(read), Some(write)) = (input, read, write)
            && let Some(prompt) = input.checked_add(read).and_then(|n| n.checked_add(write))
            && prompt > 0
        {
            facts.insert("cacheHitRatio".into(), (read as f64 / prompt as f64).into());
        }
        // OMP utils/token-rate.ts outputRate uses the whole request, including TTFT.
        if let (Some(tokens), Some(ms)) = (output, duration)
            && tokens > 0
            && ms >= 100.0
        {
            facts.insert(
                "tokensPerSecond".into(),
                (tokens as f64 * 1000.0 / ms).into(),
            );
        }
    }
    (!facts.is_empty()).then_some(Value::Object(facts))
}

impl Streams {
    pub(super) fn clear(&mut self) {
        self.messages.clear();
        self.anonymous = None;
        self.tool_requests.clear();
    }

    pub(super) fn take_tool_request(&mut self, id: &str) -> Option<Value> {
        self.tool_requests.remove(id).map(|request| request.facts)
    }

    /// An interrupt can land between message_end and dispatch. Native replay
    /// shows such a call as a tool that never ran, so live closes it the same way.
    pub(super) fn undispatched(&mut self) -> Vec<(String, ToolRequest)> {
        self.tool_requests.drain().collect()
    }

    /// Live and replay choose the same host: the final text/thought, otherwise
    /// the first visible call. A todo is hidden and poll cards can be reused.
    pub(super) fn request(&mut self, message: &Value) -> Option<Value> {
        let facts = request_usage(message)?;
        let content = array(&message["content"]);
        if !content.iter().any(|block| match string(&block["type"]) {
            "text" => !string(&block["text"]).is_empty(),
            "thinking" => !string(&block["thinking"]).is_empty(),
            _ => false,
        }) && !matches!(
            string(&message["stopReason"]),
            "error" | "aborted" | "length"
        ) && let Some((id, block)) = content.iter().find_map(|block| {
            if block["type"] != "toolCall"
                || block["name"] == "todo"
                || (block["name"] == "subagent" && block["arguments"]["poll"].is_array())
            {
                return None;
            }
            Some((first(&[&block["id"]])?, block))
        }) {
            let request = ToolRequest {
                name: string(&block["name"]).into(),
                args: block["arguments"].clone(),
                facts,
            };
            self.tool_requests.insert(id.into(), request);
            return None;
        }
        Some(facts)
    }

    fn message(&mut self, frame: &Value) -> &mut Message {
        if let Some(id) = frame["messageId"].as_str() {
            if !self.messages.contains_key(id) {
                self.messages
                    .insert(id.into(), Message::new(&frame["message"]));
            }
            self.messages.get_mut(id).unwrap()
        } else {
            self.anonymous
                .get_or_insert_with(|| Message::new(&frame["message"]))
        }
    }

    /// OMP clones its shared partial only when its loop reaches `start`, after
    /// the provider may already have queued content events. Each of those still
    /// follows as an update (a delta, or a cumulative full-mode snapshot), so
    /// publishing this clone would emit its prefix twice and contradict the
    /// final body. The start only opens the message; updates and the end supply it.
    pub(super) fn start(&mut self, frame: &Value) {
        if frame["messageId"].as_str().is_none() {
            self.anonymous = None;
        }
        self.message(frame);
    }

    pub(super) fn update(&mut self, frame: &Value) -> Vec<Value> {
        let message = self.message(frame);
        if frame["message"]["content"].is_array() {
            // Full-mode snapshots can include subsequent deltas already queued by OMP.
            return message.snapshot(&frame["message"], false);
        }
        let update = &frame["assistantMessageEvent"];
        let kind = string(&update["type"]);
        let thinking = match kind {
            "text_start" | "text_delta" | "text_end" => false,
            "thinking_start" | "thinking_delta" | "thinking_end" => true,
            _ => return Vec::new(),
        };
        let index = update["contentIndex"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0);
        match kind {
            "text_delta" | "thinking_delta" => {
                message.append(index, thinking, string(&update["delta"]))
            }
            _ => {
                let complete = matches!(kind, "text_end" | "thinking_end");
                let text = if complete {
                    update["content"].as_str()
                } else {
                    update["block"][if thinking { "thinking" } else { "text" }].as_str()
                };
                // Delta-mode end events may omit content. Only a supplied body,
                // including an explicit empty string, is authoritative.
                message.reconcile(
                    index,
                    thinking,
                    text.unwrap_or_default(),
                    complete && text.is_some(),
                    complete.then_some(true),
                );
                message.drain()
            }
        }
    }

    pub(super) fn finish(&mut self, frame: &Value) -> Vec<Value> {
        let mut message = match frame["messageId"].as_str() {
            Some(id) => self.messages.remove(id),
            None => self.anonymous.take(),
        }
        .unwrap_or_else(|| Message::new(&frame["message"]));
        let mut request = self.request(&frame["message"]);
        let mut items = message.snapshot(&frame["message"], true);
        if !message.conflicts.is_empty() {
            let content = frame["message"]["content"].as_array();
            let valid = content.is_some_and(|blocks| {
                blocks.iter().all(|block| match string(&block["type"]) {
                    "thinking" => block["thinking"].is_string(),
                    "text" => block["text"].is_string(),
                    _ => true,
                })
            });
            if valid {
                let mut authoritative: Vec<Value> = content
                    .unwrap()
                    .iter()
                    .filter_map(|block| {
                        let (thinking, text) = match string(&block["type"]) {
                            "thinking" => (true, string(&block["thinking"])),
                            "text" => (false, string(&block["text"])),
                            _ => return None,
                        };
                        (!text.is_empty()).then(|| text_item(&message.id, thinking, text))
                    })
                    .collect();
                if let Some(facts) = request.take() {
                    if authoritative.is_empty() {
                        authoritative.push(text_item(&message.id, true, ""));
                    }
                    authoritative.last_mut().unwrap()["ompRequest"] = facts;
                }
                // A conflict in buffered fragments has no published repair anchor.
                if message.last_emitted.is_none() {
                    return authoritative;
                }
                let conflicts: Vec<_> = message.conflicts.values().take(8).collect();
                items.push(json!({
                    "type":"omp_authoritative_message", "messageId":message.id,
                    "items":authoritative,
                    "diagnostic":{"rpcMessageId":frame["messageId"],
                        "responseId":frame["message"]["responseId"],"conflicts":conflicts},
                }));
            } else {
                items.push(json!({"type":"error",
                    "message":"OMP final content is unavailable or invalid; retained streamed content requires native-history recovery.",
                    "metadata":{"ompStreamMessageId":message.id,"reason":"invalid_authoritative_message"}}));
            }
        }
        if let Some(facts) = request {
            // Often every byte has streamed already. Close the same run with
            // an empty suffix; never repeat the answer to deliver its usage.
            if items.is_empty() || !message.conflicts.is_empty() {
                let thinking = message
                    .last_emitted
                    .is_none_or(|index| message.blocks[&index].thinking);
                let mut suffix = text_item(&message.id, thinking, "");
                suffix["ompRequest"] = facts;
                // Close the retained prefix before any invalid-body diagnostic.
                items.insert(0, suffix);
            } else {
                items.last_mut().unwrap()["ompRequest"] = facts;
            }
        }
        items
    }
}

#[cfg(test)]
mod tests {
    use super::super::Mapper;
    use serde_json::{Value, json};

    fn start(id: &str, content: Value) -> Value {
        json!({"type":"message_start","messageId":id,"message":{"role":"assistant","content":content}})
    }

    fn update(id: &str, index: usize, kind: &str, value: &str) -> Value {
        json!({"type":"message_update","messageId":id,"message":{"role":"assistant"},
            "assistantMessageEvent":{"type":kind,"contentIndex":index,"delta":value,"content":value}})
    }

    fn end(id: &str, content: Value) -> Value {
        json!({"type":"message_end","messageId":id,
            "message":{"role":"assistant","responseId":"late-response","content":content,"stopReason":"stop"}})
    }

    fn rendered(events: &[Value], kind: &str) -> String {
        events
            .iter()
            .filter(|event| event["item"]["type"] == kind)
            .filter_map(|event| event["item"]["text"].as_str())
            .collect()
    }

    #[test]
    fn omp_request_counts_only_reported_buckets_and_full_duration() {
        let mut message = json!({"duration":2000,"ttft":500,
            "usage":{"input":10,"output":60,"cacheRead":75,"cacheWrite":15,
                "reasoningTokens":50,"cost":{"total":0.0123},
                "orchestration":{"input":2,"output":3,"cacheRead":4}}});
        assert_eq!(
            super::request_usage(&message).unwrap(),
            json!({
                "durationMs":2000.0,"ttftMs":500.0,"totalCostUsd":0.0123,
                "inputTokens":12,"outputTokens":63,"cacheReadTokens":79,
                "cacheWriteTokens":15,"totalTokens":169,"cacheHitRatio":0.75,
                "tokensPerSecond":30.0
            })
        );
        message["usage"]["totalTokens"] = json!(200);
        message["duration"] = json!(99);
        let facts = super::request_usage(&message).unwrap();
        assert_eq!(facts["totalTokens"], 200);
        assert!(facts.get("tokensPerSecond").is_none());
        message["usage"]["tokensMissing"] = json!(true);
        assert_eq!(
            super::request_usage(&message).unwrap(),
            json!({"durationMs":99.0,"ttftMs":500.0})
        );
    }

    #[test]
    fn omp_request_distinguishes_zero_missing_and_undefined_rates() {
        for message in [
            json!({}),
            json!({"usage":{"tokensMissing":true,"input":0}}),
            json!({"model":"<synthetic>","usage":{"totalTokens":0}}),
            json!({"usage":{"input":-1,"output":"10","cost":{"total":-5}}}),
        ] {
            assert!(super::request_usage(&message).is_none());
        }
        assert_eq!(
            super::request_usage(&json!({"usage":{"output":2,"cacheRead":0}})).unwrap(),
            json!({"outputTokens":2,"cacheReadTokens":0})
        );
        let mut message = json!({"duration":0,"ttft":0,
            "usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"cost":{"total":0}}});
        assert_eq!(
            super::request_usage(&message).unwrap(),
            json!({
                "inputTokens":0,"outputTokens":0,"cacheReadTokens":0,"cacheWriteTokens":0,
                "totalTokens":0,"totalCostUsd":0.0,"durationMs":0.0,"ttftMs":0.0
            })
        );
        message["usage"]["input"] = json!(20);
        assert_eq!(
            super::request_usage(&message).unwrap()["cacheHitRatio"],
            0.0
        );
    }

    #[test]
    fn omp_request_survives_authoritative_repair_and_stays_in_child() {
        let mut mapper = Mapper::new("omp", "custom");
        mapper.map(&update("id", 0, "text_delta", "old"));
        let mut frame = end("id", json!([{"type":"text","text":"revised"}]));
        frame["message"]["usage"] = json!({"totalTokens":12});
        let repaired = mapper.map(&frame);
        assert_eq!(repaired.len(), 1);
        assert_eq!(repaired[0]["items"][0]["ompRequest"]["totalTokens"], 12);
        let events =
            mapper.map(&json!({"type":"subagent_event","payload":{"id":"child","event":frame}}));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["event"]["id"], "child");
        assert_eq!(events[0]["event"]["item"]["ompRequest"]["totalTokens"], 12);
        let next = mapper.map(&end("id", json!([{"type":"text","text":"parent"}])));
        assert!(next[0]["item"].get("ompRequest").is_none());
    }

    #[test]
    fn omp_request_interrupted_before_tool_dispatch_is_closed_once() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.begin_turn("turn");
        let mut frame = end(
            "id",
            json!([{"type":"toolCall","name":"read","id":"call","arguments":{"path":"a.rs"}}]),
        );
        frame["message"]["stopReason"] = json!("toolUse");
        frame["message"]["usage"] = json!({"input":17});
        assert!(mapper.map(&frame).is_empty());
        let events = mapper.cancel_work();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["turnId"], "turn");
        // Native replay shows this call as a tool row; the same identity lets
        // a later history refresh reconcile instead of rejecting the replay.
        let item = &events[0]["item"];
        assert_eq!(item["type"], "tool_call");
        assert_eq!(item["callId"], "call");
        assert_eq!(item["name"], "read");
        assert_eq!(item["status"], "canceled");
        assert_eq!(item["ompRequest"]["inputTokens"], 17);
        let mut replay = Mapper::new("omp", "omp");
        replay.begin_turn("turn");
        let replayed = replay.replay_message(&frame["message"], Some("id"));
        let replayed = replayed
            .iter()
            .find(|event| event["item"]["callId"] == "call")
            .unwrap();
        assert_eq!(replayed["item"]["ompRequest"], item["ompRequest"]);
        assert!(mapper.cancel_work().is_empty());

        mapper.map(&frame);
        let closed = mapper.map(&json!({"type":"turn_end"}));
        assert_eq!(closed, events);
        let next = mapper.map(&json!({"type":"tool_execution_start","toolCallId":"call",
            "toolName":"read","args":{"path":"new"}}));
        assert!(next[0]["item"].get("ompRequest").is_none());
    }

    #[test]
    fn omp_request_terminal_text_overtakes_an_unpublished_shell() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.map(&update("id", 0, "text_start", ""));
        let mut frame = end(
            "id",
            json!([
                {"type":"toolCall","name":"read","id":"call"},
                {"type":"text","text":"answer"}
            ]),
        );
        frame["message"]["usage"] = json!({"output":4});
        let events = mapper.map(&frame);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["item"]["text"], "answer");
        assert_eq!(events[0]["item"]["ompRequest"]["outputTokens"], 4);

        assert!(
            mapper
                .map(&update("id", 0, "thinking_delta", " "))
                .is_empty()
        );
        assert!(
            mapper
                .map(&update("id", 0, "text_delta", "draft"))
                .is_empty()
        );
        let events = mapper.map(&frame);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], "timeline");
        assert_eq!(events[0]["item"]["text"], "answer");
        assert_eq!(events[0]["item"]["ompRequest"]["outputTokens"], 4);
    }

    #[test]
    fn omp_request_failure_without_agent_end_messages_keeps_bounded_error_context() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.begin_turn("turn");
        let mut frame = end(
            "id",
            json!([
                {"type":"thinking","thinking":"not part of the error"},
                {"type":"text","text":"  first"},
                {"type":"text","text":"가".repeat(600)}
            ]),
        );
        frame["message"]["stopReason"] = json!("error");
        frame["message"]["usage"] = json!({"output":20});
        let events = mapper.map(&frame);
        assert_eq!(
            events.last().unwrap()["item"]["ompRequest"]["outputTokens"],
            20
        );
        let end = mapper.map(&json!({"type":"agent_end","messages":[]}));
        assert_eq!(end.len(), 1);
        assert_eq!(end[0]["type"], "turn_failed");
        let error = end[0]["error"].as_str().unwrap();
        assert!(error.ends_with(&format!("partial=\"first\\n\\n{}\")", "가".repeat(493))));
    }

    #[test]
    fn omp_request_repair_to_empty_and_invalid_body_keep_a_text_host() {
        let mut mapper = Mapper::new("omp", "omp");
        for content in [json!([]), json!([{"type":"text","text":null}])] {
            let prefix = mapper.map(&update("id", 0, "text_delta", "draft"));
            let marker = &prefix[0]["item"]["metadata"]["ompStreamMessageId"];
            let mut frame = end("id", content);
            frame["message"]["usage"] = json!({"totalTokens":12});
            frame["message"]["stopReason"] = json!("aborted");
            let events = mapper.map(&frame);
            let item = if frame["message"]["content"] == json!([]) {
                assert_eq!(events.len(), 1);
                assert_eq!(events[0]["type"], "timeline_reconcile");
                assert_eq!(events[0]["items"][0]["type"], "reasoning");
                &events[0]["items"][0]
            } else {
                assert_eq!(events.len(), 2);
                assert_eq!(events[1]["item"]["type"], "error");
                assert!(events[1]["item"].get("ompRequest").is_none());
                assert_eq!(events[0]["item"]["type"], "assistant_message");
                &events[0]["item"]
            };
            assert_eq!(item["text"], "");
            assert_eq!(item["metadata"]["ompStreamMessageId"], *marker);
            assert_eq!(item["ompRequest"]["totalTokens"], 12);
        }
    }

    #[test]
    #[ignore = "explicit OMP stream timing"]
    fn perf_omp_pending_separators() {
        let separator = " \t\n\u{2003}".repeat(12);
        let frame = update("s", 0, "thinking_delta", &separator);
        let expected = format!("{}x", separator.repeat(512));
        for _ in 0..5 {
            let mut mapper = Mapper::new("omp", "omp");
            mapper.begin_turn("turn");
            mapper.map(&start("s", json!([])));
            let start = std::time::Instant::now();
            for _ in 0..512 {
                assert!(mapper.map(&frame).is_empty());
            }
            let flush = mapper.map(&update("s", 0, "thinking_delta", "x"));
            eprintln!("OMP 512 pending separators: {:?}", start.elapsed());
            assert_eq!(rendered(&flush, "reasoning"), expected);
            let final_events =
                mapper.map(&end("s", json!([{"type":"thinking","thinking":expected}])));
            assert!(rendered(&final_events, "reasoning").is_empty());
        }
    }

    #[test]
    #[ignore = "explicit OMP stream timing"]
    fn perf_omp_deltas_after_completed_blocks() {
        const PREFIX: usize = 768;
        const DELTAS: usize = 512;
        let mut content: Vec<_> = (0..PREFIX)
            .map(|index| {
                if index % 2 == 0 {
                    json!({"type":"text","text":format!("text {index}")})
                } else {
                    json!({"type":"thinking","thinking":format!("thought {index}")})
                }
            })
            .collect();
        content.push(json!({"type":"thinking","thinking":""}));
        let prefill = json!({"type":"message_update","messageId":"s",
            "message":{"role":"assistant","content":content}});
        let thought = update("s", PREFIX, "thinking_delta", "x");
        let thought_body = "x".repeat(DELTAS);
        let thought_end = update("s", PREFIX, "thinking_end", &thought_body);
        let text = update("s", PREFIX + 1, "text_delta", "y");
        content[PREFIX]["thinking"] = json!(thought_body);
        content.push(json!({"type":"text","text":format!("{}!", "y".repeat(DELTAS))}));
        for _ in 0..5 {
            let mut mapper = Mapper::new("omp", "omp");
            mapper.begin_turn("turn");
            assert!(mapper.map(&start("s", json!([]))).is_empty());
            let prefix = mapper.map(&prefill);
            assert_eq!(prefix.len(), PREFIX);
            let mut events = Vec::with_capacity(2 * DELTAS);
            let now = std::time::Instant::now();
            for _ in 0..DELTAS {
                events.extend(mapper.map(&thought));
            }
            let boundary = mapper.map(&thought_end);
            for _ in 0..DELTAS {
                events.extend(mapper.map(&text));
            }
            eprintln!(
                "OMP {PREFIX} completed blocks, {} short deltas: {:?}",
                2 * DELTAS,
                now.elapsed()
            );
            assert!(boundary.is_empty());
            assert_eq!(events.len(), 2 * DELTAS);
            let tail = mapper.map(&end("s", json!(content)));
            assert_eq!(tail.len(), 1);
            let marker = &prefix[0]["item"]["messageId"];
            let expected = content[..PREFIX]
                .iter()
                .map(|block| match block["type"].as_str() {
                    Some("text") => ("assistant_message", block["text"].as_str().unwrap()),
                    _ => ("reasoning", block["thinking"].as_str().unwrap()),
                })
                .chain(std::iter::repeat_n(("reasoning", "x"), DELTAS))
                .chain(std::iter::repeat_n(("assistant_message", "y"), DELTAS))
                .chain([("assistant_message", "!")]);
            for (event, (kind, text)) in prefix.iter().chain(&events).chain(&tail).zip(expected) {
                let item = &event["item"];
                assert_eq!(event["type"], "timeline");
                assert_eq!(item["type"], kind);
                assert_eq!(item["text"], text);
                assert_eq!(item["metadata"]["ompStreamMessageId"], *marker);
                if kind == "assistant_message" {
                    assert_eq!(item["messageId"], *marker);
                }
            }
        }
    }

    #[test]
    fn omp_drain_frontier_rewinds_for_short_snapshots_and_late_holes() {
        let mut mapper = Mapper::new("omp", "omp");
        let id = "s";
        let mut events = mapper.map(&update(id, 0, "text_end", "first"));
        events.extend(mapper.map(&update(id, 2, "thinking_end", "thought")));
        let delayed_start = start(id, json!([{"type":"text","text":"stale clone"}]));
        for _ in 0..2 {
            assert!(mapper.map(&delayed_start).is_empty());
        }

        // A full update ending at index 0 reopens it, without unpublishing index 2.
        let short_snapshot = json!({"type":"message_update","messageId":id,
            "message":{"role":"assistant","content":[{"type":"text","text":"first"}]}});
        assert!(mapper.map(&short_snapshot).is_empty());
        assert!(mapper.map(&update(id, 3, "text_delta", "next")).is_empty());
        events.extend(mapper.map(&update(id, 0, "text_end", "first")));
        assert_eq!(events.len(), 3);

        // An empty late start can still insert an unfinished block into a hole.
        assert!(mapper.map(&update(id, 1, "text_start", "")).is_empty());
        assert!(mapper.map(&update(id, 3, "text_delta", " more")).is_empty());
        assert!(
            mapper
                .map(&update(id, 2, "thinking_end", "thought"))
                .is_empty()
        );
        events.extend(mapper.map(&update(id, 1, "text_end", "")));
        let final_content = json!([
            {"type":"text","text":"first"},
            {"type":"text","text":""},
            {"type":"thinking","thinking":"thought"},
            {"type":"text","text":"next more!"}
        ]);
        events.extend(mapper.map(&end(id, final_content)));
        let chunks: Vec<_> = events
            .iter()
            .map(|event| event["item"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(chunks, ["first", "thought", "next", " more", "!"]);
        let marker = &events[0]["item"]["messageId"];
        assert!(
            events
                .iter()
                .all(|event| event["item"]["metadata"]["ompStreamMessageId"] == *marker)
        );
    }

    #[test]
    fn omp_drain_frontier_freezes_on_late_prior_block_conflicts() {
        let mut mapper = Mapper::new("omp", "omp");
        let id = "s";
        let first = mapper.map(&update(id, 0, "text_end", "first"));
        mapper.map(&update(id, 2, "thinking_end", "thought"));
        let current = mapper.map(&update(id, 3, "text_delta", "partial"));
        assert_eq!(rendered(&current, "assistant_message"), "partial");
        assert!(mapper.map(&update(id, 1, "text_delta", "late")).is_empty());
        assert!(
            mapper
                .map(&update(id, 0, "text_end", "first revised"))
                .is_empty()
        );
        assert!(
            mapper
                .map(&update(id, 3, "text_delta", " buffered"))
                .is_empty()
        );
        let content = json!([
            {"type":"text","text":"first"},
            {"type":"text","text":""},
            {"type":"thinking","thinking":"thought"},
            {"type":"text","text":"partial authoritative"}
        ]);
        let snapshot = json!({"type":"message_update","messageId":id,
            "message":{"role":"assistant","content":content}});
        assert!(mapper.map(&snapshot).is_empty());
        let finished = mapper.map(&end(id, content));
        assert_eq!(finished.len(), 1);
        let repair = &finished[0];
        assert_eq!(repair["type"], "timeline_reconcile");
        let marker = &first[0]["item"]["messageId"];
        assert_eq!(repair["messageId"], *marker);
        let items = repair["items"].as_array().unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| (
                    item["type"].as_str().unwrap(),
                    item["text"].as_str().unwrap()
                ))
                .collect::<Vec<_>>(),
            [
                ("assistant_message", "first"),
                ("reasoning", "thought"),
                ("assistant_message", "partial authoritative")
            ]
        );
        let conflicts = repair["diagnostic"]["conflicts"].as_array().unwrap();
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0]["block"], 0);
        assert_eq!(conflicts[0]["reason"], "later_block_overtaken");
        assert_eq!(conflicts[1]["block"], 1);
        assert_eq!(conflicts[1]["reason"], "append_after_later_block");
    }

    #[test]
    fn omp_delta_unicode_prefix_shells_and_terminal_suffix_are_emitted_once() {
        let mut mapper = Mapper::new("omp", "custom-omp");
        mapper.begin_turn("turn");
        // The start clone opens the message only; a block shell may carry its prefix.
        let mut events = mapper.map(&start("msg-2", json!([{"type":"text","text":"원본 "}])));
        assert!(events.is_empty());
        let shell = json!({"type":"message_update","messageId":"msg-2","message":{"role":"assistant"},
            "assistantMessageEvent":{"type":"text_start","contentIndex":0,
                "block":{"type":"text","text":"원본 ","textSignature":"native-signature"}}});
        events.extend(mapper.map(&shell));
        let id = events[0]["item"]["messageId"].clone();
        for delta in ["대화", "🙂", "e", "\u{301}", "하", "하"] {
            events.extend(mapper.map(&update("msg-2", 0, "text_delta", delta)));
        }
        events.extend(mapper.map(&end(
            "msg-2",
            json!([{"type":"text","text":"원본 대화🙂e\u{301}하하 끝"}]),
        )));
        assert_eq!(
            rendered(&events, "assistant_message"),
            "원본 대화🙂e\u{301}하하 끝"
        );
        assert!(events.iter().all(|event| event["provider"] == "custom-omp"
            && event["turnId"] == "turn"
            && event["item"]["messageId"] == id));
        assert_eq!(
            mapper
                .map(&json!({"type":"agent_end","messages":[]}))
                .last()
                .unwrap()["type"],
            "turn_completed"
        );
    }

    #[test]
    fn omp_delta_start_clone_ahead_of_queued_deltas_publishes_each_byte_once() {
        // Daemon 0.13.26 logged 240 `published_prefix_changed` conflicts, all on
        // thinking block 0, each with first_difference = the clone length and an
        // emitted body that long plus the unconfirmed "\n\n" tail beyond the final
        // one: the message_start clone already held the first queued deltas, which
        // then arrived again. The conflict withheld the answer until message_end.
        let thinking = "I'm sorting the fixes by file ownership so every agent owns its files.\n\n";
        let clone = &thinking[..42];
        let mut mapper = Mapper::new("omp", "omp");
        mapper.begin_turn("turn");
        let mut events = mapper.map(&start(
            "msg-2",
            json!([{"type":"thinking","thinking":clone}]),
        ));
        events.extend(
            mapper.map(&json!({"type":"message_update","messageId":"msg-2",
            "message":{"role":"assistant"},
            "assistantMessageEvent":{"type":"thinking_start","contentIndex":0,
                "block":{"type":"thinking","thinking":""}}})),
        );
        for delta in [&thinking[..2], &thinking[2..42], &thinking[42..]] {
            events.extend(mapper.map(&update("msg-2", 0, "thinking_delta", delta)));
        }
        events.extend(mapper.map(&update("msg-2", 0, "thinking_end", thinking)));
        for delta in ["파일별로 ", "정리했습니다."] {
            events.extend(mapper.map(&update("msg-2", 1, "text_delta", delta)));
        }
        // The answer streams while the message is still open.
        assert_eq!(
            rendered(&events, "assistant_message"),
            "파일별로 정리했습니다."
        );
        events.extend(mapper.map(&end(
            "msg-2",
            json!([
                {"type":"thinking","thinking":thinking},
                {"type":"text","text":"파일별로 정리했습니다."}
            ]),
        )));
        assert!(
            events
                .iter()
                .all(|event| event["type"] == "timeline" && event["item"].is_object())
        );
        assert_eq!(rendered(&events, "reasoning"), thinking);
        assert_eq!(
            rendered(&events, "assistant_message"),
            "파일별로 정리했습니다."
        );
    }

    #[test]
    fn omp_delta_multiple_text_thinking_blocks_and_tool_shells_preserve_order() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.begin_turn("turn");
        mapper.map(&start("msg-2", json!([])));
        let mut events = Vec::new();
        for (index, kind, prefix, suffix) in [
            (0, "thinking", "생각", " 하나"),
            (1, "text", "한글", " 답변"),
            (3, "thinking", "추가", " 생각"),
            (4, "text", "다음", " 답변"),
        ] {
            let shell = json!({"type":"message_update","messageId":"msg-2","message":{"role":"assistant"},
                "assistantMessageEvent":{"type":format!("{kind}_start"),"contentIndex":index,
                    "block":{"type":kind}}});
            assert!(mapper.map(&shell).is_empty());
            events.extend(mapper.map(&update("msg-2", index, &format!("{kind}_delta"), prefix)));
            events.extend(mapper.map(&update(
                "msg-2",
                index,
                &format!("{kind}_end"),
                &format!("{prefix}{suffix}"),
            )));
            if index == 1 {
                for kind in ["toolcall_start", "toolcall_delta", "toolcall_end"] {
                    assert!(mapper.map(&json!({"type":"message_update","messageId":"msg-2","message":{"role":"assistant"},
                        "assistantMessageEvent":{"type":kind,"contentIndex":2,"delta":"{\"query\":\"한글\"}",
                            "block":{"type":"toolCall","id":"call","name":"host_tool"}}})).is_empty());
                }
            }
        }
        let content = json!([
            {"type":"thinking","thinking":"생각 하나"}, {"type":"text","text":"한글 답변"},
            {"type":"toolCall","id":"call","name":"host_tool","arguments":{"query":"한글"}},
            {"type":"thinking","thinking":"추가 생각"}, {"type":"text","text":"다음 답변"}
        ]);
        assert!(mapper.map(&end("msg-2", content)).is_empty());
        assert_eq!(rendered(&events, "assistant_message"), "한글 답변다음 답변");
        assert_eq!(rendered(&events, "reasoning"), "생각 하나추가 생각");
        let chunks: Vec<_> = events
            .iter()
            .map(|event| event["item"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(
            chunks,
            [
                "생각", " 하나", "한글", " 답변", "추가", " 생각", "다음", " 답변"
            ]
        );
        let running = mapper.map(&json!({"type":"tool_execution_start","toolCallId":"call","toolName":"host_tool","args":{"query":"한글"}}));
        assert_eq!(
            running[0]["item"]["detail"]["input"],
            json!({"query":"한글"})
        );
        let done = mapper.map(
            &json!({"type":"tool_execution_end","toolCallId":"call","toolName":"host_tool",
            "result":{"content":[{"type":"text","text":"검색 결과"}]}}),
        );
        assert_eq!(done[0]["item"]["status"], "completed");
        assert_eq!(done[0]["item"]["detail"]["input"], json!({"query":"한글"}));
        assert_eq!(
            done[0]["item"]["detail"]["output"]["content"][0]["text"],
            "검색 결과"
        );
    }

    #[test]
    fn omp_delta_interleaved_message_and_block_state_never_blends() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.begin_turn("turn");
        mapper.map(&start("a", json!([])));
        let a = mapper.map(&update("a", 0, "text_delta", "첫"));
        mapper.map(&start("b", json!([])));
        let b = mapper.map(&update("b", 0, "text_delta", "둘"));
        assert_ne!(a[0]["item"]["messageId"], b[0]["item"]["messageId"]);
        let a_end = mapper.map(&end("a", json!([{"type":"text","text":"첫째"}])));
        let b_more = mapper.map(&update("b", 0, "text_delta", "째"));
        assert_eq!(a_end[0]["item"]["messageId"], a[0]["item"]["messageId"]);
        assert_eq!(a_end[0]["item"]["text"], "째");
        assert_eq!(b_more[0]["item"]["messageId"], b[0]["item"]["messageId"]);
        assert!(
            mapper
                .map(&end("b", json!([{"type":"text","text":"둘째"}])))
                .is_empty()
        );

        mapper.map(&start("c", json!([])));
        mapper.map(&start("d", json!([])));
        mapper.map(&update("c", 0, "thinking_delta", "생각"));
        mapper.map(&update("d", 0, "thinking_delta", "계획"));
        assert_eq!(
            rendered(
                &mapper.map(&end("c", json!([{"type":"thinking","thinking":"생각 끝"}]))),
                "reasoning"
            ),
            " 끝"
        );
        assert_eq!(
            rendered(
                &mapper.map(&end(
                    "d",
                    json!([{"type":"thinking","thinking":"계획 완료"}])
                )),
                "reasoning"
            ),
            " 완료"
        );
    }

    #[test]
    fn omp_delta_terminal_only_and_unstreamed_trailing_blocks_match_replay_content() {
        let mut mapper = Mapper::new("omp", "omp");
        let message = end(
            "msg-2",
            json!([
                {"type":"thinking","thinking":"생각🙂"}, {"type":"text","text":"한글 답변"},
                {"type":"thinking","thinking":"다른 생각"}, {"type":"text","text":"끝"}
            ]),
        );
        let events = mapper.map(&message);
        let replay = Mapper::new("omp", "omp").replay_message(&message["message"], None);
        let contents = |rows: &[Value]| {
            rows.iter()
                .map(|row| (row["item"]["type"].clone(), row["item"]["text"].clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(contents(&events), contents(&replay));

        mapper.map(&start("msg-3", json!([])));
        let mut streamed = mapper.map(&update("msg-3", 0, "text_delta", "먼저"));
        streamed.extend(mapper.map(&end(
            "msg-3",
            json!([
                {"type":"text","text":"먼저 완료"}, {"type":"thinking","thinking":"나중 생각"},
                {"type":"text","text":"마지막"}
            ]),
        )));
        assert_eq!(rendered(&streamed, "assistant_message"), "먼저 완료마지막");
        assert_eq!(rendered(&streamed, "reasoning"), "나중 생각");
    }

    #[test]
    fn omp_delta_reset_resume_and_reused_rpc_ids_do_not_reuse_stream_prefixes() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.begin_turn("before");
        mapper.map(&start("msg-2", json!([])));
        let before = mapper.map(&update("msg-2", 0, "text_delta", "이전"));
        // Runtime restarts reuse msg-N but must not reset the turn lifecycle.
        mapper.reset_streams();
        assert_eq!(mapper.active_turn_id(), Some("before"));
        mapper.map(&start("msg-2", json!([])));
        let resumed = mapper.map(&update("msg-2", 0, "text_delta", "이전"));
        assert_eq!(rendered(&resumed, "assistant_message"), "이전");
        assert_ne!(
            before[0]["item"]["messageId"],
            resumed[0]["item"]["messageId"]
        );
        let history = end("history", json!([{"type":"text","text":"기록"}]));
        mapper.replay_message(&history["message"], None);
        assert_eq!(
            rendered(
                &mapper.map(&end("msg-2", json!([{"type":"text","text":"이전 재개"}]))),
                "assistant_message"
            ),
            " 재개"
        );
        mapper.end_turn();
        mapper.begin_turn("after");
        assert_eq!(
            rendered(
                &mapper.map(&end("msg-2", json!([{"type":"text","text":"이전"}]))),
                "assistant_message"
            ),
            "이전"
        );
        mapper.map(&update("abandoned", 0, "text_delta", "중단"));
        mapper.begin_turn("replacement");
        assert_eq!(
            rendered(
                &mapper.map(&end("abandoned", json!([{"type":"text","text":"중단"}]))),
                "assistant_message"
            ),
            "중단"
        );
    }

    #[test]
    fn omp_codex_summary_separator_is_not_published_before_authoritative_end() {
        // OMP 18.18.8, protocol 2 delta mode, openai-codex/gpt-6-astra high:
        // the summary and separator are separate deltas; neither end retains it.
        let summary = "**합동식을 대입해 최소해를 계산합니다**";
        let mut mapper = Mapper::new("omp", "omp");
        mapper.map(&start("msg-2", json!([{"type":"thinking","thinking":""}])));
        assert!(
            mapper
                .map(&json!({"type":"message_update","messageId":"msg-2",
            "message":{"role":"assistant"},
            "assistantMessageEvent":{"type":"thinking_start","contentIndex":0,
                "block":{"type":"thinking","thinking":""}}}))
                .is_empty()
        );
        let mut events = mapper.map(&json!({"type":"message_update","messageId":"msg-2",
            "message":{"role":"assistant"},
            "assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":summary}}));
        assert_eq!(rendered(&events, "reasoning"), summary);
        assert!(
            mapper
                .map(&json!({"type":"message_update","messageId":"msg-2",
            "message":{"role":"assistant"},
            "assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"\n\n"}}))
                .is_empty()
        );
        assert!(
            mapper
                .map(&json!({"type":"message_update","messageId":"msg-2",
            "message":{"role":"assistant"},
            "assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":summary,
                "block":{"type":"thinking","summary":true}}}))
                .is_empty()
        );
        events.extend(mapper.map(&update(
            "msg-2",
            1,
            "text_delta",
            "가장 작은 양의 정수는 **423**입니다.",
        )));
        assert!(
            mapper
                .map(&end(
                    "msg-2",
                    json!([
                        {"type":"thinking","thinking":summary,"summary":true},
                        {"type":"text","text":"가장 작은 양의 정수는 **423**입니다."}
                    ])
                ))
                .is_empty()
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["item"]["type"], "reasoning");
        assert_eq!(events[1]["item"]["type"], "assistant_message");
    }

    #[test]
    fn omp_multiple_thinking_blocks_keep_summary_boundaries_in_order() {
        let mut mapper = Mapper::new("omp", "omp");
        let mut events = Vec::new();
        for (index, summary) in ["첫 요약🙂", "두 번째\n\n요약", "마지막 요약"]
            .iter()
            .enumerate()
        {
            events.extend(mapper.map(&update("msg-2", index, "thinking_delta", summary)));
            assert!(
                mapper
                    .map(&update("msg-2", index, "thinking_delta", "\n\n"))
                    .is_empty()
            );
            assert!(
                mapper
                    .map(&update("msg-2", index, "thinking_end", summary))
                    .is_empty()
            );
        }
        events.extend(mapper.map(&update("msg-2", 3, "text_delta", "답변")));
        assert!(
            mapper
                .map(&end(
                    "msg-2",
                    json!([
                        {"type":"thinking","thinking":"첫 요약🙂"},
                        {"type":"thinking","thinking":"두 번째\n\n요약"},
                        {"type":"thinking","thinking":"마지막 요약"},
                        {"type":"text","text":"답변"}
                    ])
                ))
                .is_empty()
        );
        let chunks: Vec<_> = events
            .iter()
            .map(|event| {
                (
                    event["item"]["type"].as_str().unwrap(),
                    event["item"]["text"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            chunks,
            [
                ("reasoning", "첫 요약🙂"),
                ("reasoning", "두 번째\n\n요약"),
                ("reasoning", "마지막 요약"),
                ("assistant_message", "답변"),
            ]
        );
    }

    #[test]
    fn omp_thinking_preserves_internal_and_authoritative_unicode_whitespace() {
        let mut mapper = Mapper::new("omp", "omp");
        let mut events = Vec::new();
        assert!(
            mapper
                .map(&update("msg-2", 0, "thinking_delta", "\u{2003}"))
                .is_empty()
        );
        events.extend(mapper.map(&update("msg-2", 0, "thinking_delta", "원본🙂e\u{301}")));
        let separator = "\n\t\u{2003}\u{3000}\u{a0}";
        assert!(
            mapper
                .map(&update("msg-2", 0, "thinking_delta", separator))
                .is_empty()
        );
        events.extend(mapper.map(&update("msg-2", 0, "thinking_delta", "다음\u{200b}")));
        assert_eq!(
            events[1]["item"]["text"],
            format!("{separator}다음\u{200b}")
        );
        assert!(
            mapper
                .map(&update("msg-2", 0, "thinking_delta", "\n\n"))
                .is_empty()
        );
        let final_body = format!("\u{2003}원본🙂e\u{301}{separator}다음\u{200b}\n\n");
        events.extend(mapper.map(&update("msg-2", 0, "thinking_end", &final_body)));
        assert_eq!(events[2]["item"]["text"], "\n\n");
        assert!(
            mapper
                .map(&end(
                    "msg-2",
                    json!([
                        {"type":"thinking","thinking":final_body}
                    ])
                ))
                .is_empty()
        );
        assert_eq!(rendered(&events, "reasoning"), final_body);
        assert!(
            events
                .iter()
                .all(|event| event["item"]["type"] == "reasoning")
        );
    }

    #[test]
    fn omp_thinking_end_replaces_pending_whitespace_before_late_deltas() {
        let mut mapper = Mapper::new("omp", "omp");
        let id = "msg-2";
        let first = mapper.map(&update(id, 0, "thinking_delta", "첫🙂"));
        assert_eq!(rendered(&first, "reasoning"), "첫🙂");
        for separator in ["\u{2003}", "\r\n", "\u{3000}"] {
            assert!(
                mapper
                    .map(&update(id, 0, "thinking_delta", separator))
                    .is_empty()
            );
        }
        let closed = mapper.map(&update(id, 0, "thinking_end", "첫🙂\u{a0}"));
        assert_eq!(rendered(&closed, "reasoning"), "\u{a0}");
        for separator in ["\t", "\u{2003}"] {
            assert!(
                mapper
                    .map(&update(id, 0, "thinking_delta", separator))
                    .is_empty()
            );
        }
        let flushed = mapper.map(&update(id, 0, "thinking_delta", "다음\u{200b}\u{3000}"));
        assert_eq!(rendered(&flushed, "reasoning"), "\t\u{2003}다음\u{200b}");
        assert!(
            mapper
                .map(&end(
                    id,
                    json!([{"type":"thinking","thinking":"첫🙂\u{a0}\t\u{2003}다음\u{200b}"}])
                ))
                .is_empty()
        );
    }

    #[test]
    fn omp_buffered_thinking_end_then_late_delta_keeps_whitespace_pending() {
        let mut mapper = Mapper::new("omp", "omp");
        let id = "msg-2";
        let first = mapper.map(&update(id, 0, "text_delta", "앞"));
        assert_eq!(rendered(&first, "assistant_message"), "앞");
        for (kind, text) in [
            ("thinking_delta", "unpublished\u{3000}"),
            ("thinking_end", "\u{a0}"),
            ("thinking_delta", "\u{2003}"),
        ] {
            assert!(mapper.map(&update(id, 1, kind, text)).is_empty());
        }
        assert!(mapper.map(&update(id, 0, "text_end", "앞")).is_empty());
        let flushed = mapper.map(&update(id, 1, "thinking_delta", "뒤🙂"));
        assert_eq!(rendered(&flushed, "reasoning"), "\u{a0}\u{2003}뒤🙂");
        assert!(
            mapper
                .map(&end(
                    id,
                    json!([
                        {"type":"text","text":"앞"},
                        {"type":"thinking","thinking":"\u{a0}\u{2003}뒤🙂"}
                    ])
                ))
                .is_empty()
        );
    }

    #[test]
    fn omp_unconfirmed_thinking_tail_blocks_later_content_until_authority() {
        for full_snapshot in [false, true] {
            let mut mapper = Mapper::new("omp", "omp");
            let mut events = mapper.map(&update("msg-2", 0, "thinking_delta", "첫🙂"));
            assert!(
                mapper
                    .map(&update("msg-2", 0, "thinking_delta", "\n\n"))
                    .is_empty()
            );
            let frame = if full_snapshot {
                json!({"type":"message_update","messageId":"msg-2",
                    "message":{"role":"assistant","content":[
                        {"type":"thinking","thinking":"첫🙂\n\n"},{"type":"text","text":"답변"}
                    ]},"assistantMessageEvent":{"type":"text_delta","contentIndex":1,"delta":"답변"}})
            } else {
                assert!(
                    mapper
                        .map(&update("msg-2", 1, "text_delta", "답변"))
                        .is_empty()
                );
                json!({"type":"message_update","messageId":"msg-2",
                    "message":{"role":"assistant"},
                    "assistantMessageEvent":{"type":"thinking_end","contentIndex":0}})
            };
            assert!(mapper.map(&frame).is_empty());
            events.extend(mapper.map(&end(
                "msg-2",
                json!([
                    {"type":"thinking","thinking":"첫🙂"},{"type":"text","text":"답변 끝"}
                ]),
            )));
            assert_eq!(rendered(&events, "reasoning"), "첫🙂");
            assert_eq!(rendered(&events, "assistant_message"), "답변 끝");
            assert_eq!(events.len(), 2);
            assert_eq!(events[0]["item"]["type"], "reasoning");
            assert_eq!(events[1]["item"]["type"], "assistant_message");
        }
    }

    #[test]
    fn omp_delta_contentless_end_preserves_stream_and_recovers_terminal_suffix() {
        for kind in ["thinking", "text"] {
            let mut mapper = Mapper::new("omp", "omp");
            mapper.map(&start("msg-2", json!([])));
            let mut events = mapper.map(&update(
                "msg-2",
                0,
                &format!("{kind}_delta"),
                "생각🙂e\u{301}",
            ));
            let block_end = json!({"type":"message_update","messageId":"msg-2",
                "message":{"role":"assistant"},
                "assistantMessageEvent":{"type":format!("{kind}_end"),"contentIndex":0}});
            assert!(mapper.map(&block_end).is_empty());
            let block = if kind == "thinking" {
                json!({"type":"thinking","thinking":"생각🙂e\u{301} 끝"})
            } else {
                json!({"type":"text","text":"생각🙂e\u{301} 끝"})
            };
            events.extend(mapper.map(&end("msg-2", json!([block]))));
            let item_type = if kind == "thinking" {
                "reasoning"
            } else {
                "assistant_message"
            };
            assert_eq!(rendered(&events, item_type), "생각🙂e\u{301} 끝");
            assert!(
                events
                    .iter()
                    .all(|event| event["item"]["type"] == item_type)
            );
        }
    }

    #[test]
    fn omp_thinking_separator_does_not_hide_genuine_authoritative_conflicts() {
        for terminal_only in [false, true] {
            for final_body in ["", "다른 내용", "원"] {
                let mut mapper = Mapper::new("omp", "omp");
                mapper.map(&update("msg-2", 0, "thinking_delta", "원본"));
                assert!(
                    mapper
                        .map(&update("msg-2", 0, "thinking_delta", "\n\n"))
                        .is_empty()
                );
                let mut events = if terminal_only {
                    Vec::new()
                } else {
                    mapper.map(&update("msg-2", 0, "thinking_end", final_body))
                };
                events.extend(mapper.map(&end(
                    "msg-2",
                    json!([
                        {"type":"thinking","thinking":final_body}
                    ]),
                )));
                assert_eq!(events.len(), 1);
                assert_eq!(events[0]["type"], "timeline_reconcile");
                let expected = if final_body.is_empty() {
                    Vec::new()
                } else {
                    vec![final_body]
                };
                assert_eq!(
                    events[0]["items"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|item| item["text"].as_str().unwrap())
                        .collect::<Vec<_>>(),
                    expected
                );
            }
        }
    }

    #[test]
    fn omp_delta_conflicting_authority_requests_scoped_repair_without_duplicate_body() {
        for content in [
            json!([{"type":"text","text":"다른 최종 답변"}]),
            json!([{"type":"text","text":"원"}]),
            json!([]),
        ] {
            let mut mapper = Mapper::new("omp", "omp");
            mapper.begin_turn("turn");
            mapper.map(&start("msg-2", json!([])));
            mapper.map(&update("msg-2", 0, "text_delta", "원본"));
            let events = mapper.map(&end("msg-2", content));
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["type"], "timeline_reconcile");
            assert_eq!(rendered(&events, "assistant_message"), "");
            assert_eq!(
                mapper
                    .map(&json!({"type":"agent_end","messages":[]}))
                    .last()
                    .unwrap()["type"],
                "turn_completed"
            );
        }
    }
}

#[cfg(test)]
mod ordering_tests {
    use super::super::Mapper;
    use serde_json::{Value, json};

    #[test]
    fn omp_delta_interleaved_blocks_wait_for_prior_block_authority() {
        let mut mapper = Mapper::new("omp", "omp");
        let delta = |index, text| {
            json!({"type":"message_update","messageId":"msg-2",
            "message":{"role":"assistant"},
            "assistantMessageEvent":{"type":"text_delta","contentIndex":index,"delta":text}})
        };
        let mut events = mapper.map(&delta(0, "첫"));
        assert!(mapper.map(&delta(1, "다음")).is_empty());
        events.extend(mapper.map(&delta(0, "째")));
        events.extend(
            mapper.map(&json!({"type":"message_update","messageId":"msg-2",
            "message":{"role":"assistant"},
            "assistantMessageEvent":{"type":"text_end","contentIndex":0,"content":"첫째 완료"}})),
        );
        events.extend(mapper.map(&json!({"type":"message_end","messageId":"msg-2",
        "message":{"role":"assistant","content":[
            {"type":"text","text":"첫째 완료"},{"type":"text","text":"다음 끝"}
        ]}})));
        let rendered: String = events
            .iter()
            .filter_map(|event| event["item"]["text"].as_str())
            .collect();
        assert_eq!(rendered, "첫째 완료다음 끝");
        assert!(
            events
                .iter()
                .all(|event| event["item"]["type"] == "assistant_message")
        );
        let ids: Vec<&Value> = events
            .iter()
            .map(|event| &event["item"]["messageId"])
            .collect();
        assert!(ids.iter().all(|id| *id == ids[0]));
    }
}

#[cfg(test)]
mod authority_tests {
    use super::super::Mapper;
    use serde_json::json;

    #[test]
    fn omp_delta_terminal_replaces_unpublished_block_fragments() {
        let mut mapper = Mapper::new("omp", "omp");
        let mut events = mapper.map(&json!({"type":"message_update","messageId":"msg-2",
            "message":{"role":"assistant"},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"첫"}}));
        assert!(mapper.map(&json!({"type":"message_update","messageId":"msg-2",
            "message":{"role":"assistant"},"assistantMessageEvent":{"type":"text_delta","contentIndex":1,"delta":"빠진중간"}})).is_empty());
        events.extend(mapper.map(&json!({"type":"message_end","messageId":"msg-2",
        "message":{"role":"assistant","content":[
            {"type":"text","text":"첫째"},{"type":"text","text":"빠진 중간 복구🙂"}
        ]}})));
        let text: String = events
            .iter()
            .filter_map(|event| event["item"]["text"].as_str())
            .collect();
        assert_eq!(text, "첫째빠진 중간 복구🙂");
        assert!(
            events
                .iter()
                .all(|event| event["item"]["type"] == "assistant_message")
        );
    }
}

#[cfg(test)]
mod reconciliation_tests {
    use super::super::Mapper;
    use serde_json::json;

    #[test]
    fn omp_summary_heading_revision_reconciles_only_after_complete_message() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.begin_turn("turn");
        let update = |kind, content| {
            json!({"type":"message_update","messageId":"rpc-message",
            "message":{"role":"assistant"},
            "assistantMessageEvent":{"type":kind,"contentIndex":0,"delta":content,"content":content}})
        };
        let first = mapper.map(&update("thinking_delta", "**임시 제목**\n\n확정된 본문🙂"));
        let marker = first[0]["item"]["metadata"]["ompStreamMessageId"].clone();
        assert!(
            mapper
                .map(&update("thinking_end", "확정된 본문🙂"))
                .is_empty()
        );
        let finished = mapper.map(&json!({"type":"message_end","messageId":"rpc-message",
        "message":{"role":"assistant","responseId":"native-response","content":[
            {"type":"thinking","thinking":"확정된 본문🙂","summary":true},
            {"type":"text","text":"최종 답변"}
        ]}}));
        assert_eq!(finished.len(), 1);
        let repair = &finished[0];
        assert_eq!(repair["type"], "timeline_reconcile");
        assert_eq!(repair["messageId"], marker);
        assert_eq!(repair["turnId"], "turn");
        assert_eq!(repair["items"][0]["text"], "확정된 본문🙂");
        assert_eq!(repair["items"][1]["text"], "최종 답변");
        assert!(
            repair["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["metadata"]["ompStreamMessageId"] == marker)
        );
        assert_eq!(repair["diagnostic"]["rpcMessageId"], "rpc-message");
        assert_eq!(repair["diagnostic"]["responseId"], "native-response");
        assert_eq!(
            repair["diagnostic"]["conflicts"][0]["reason"],
            "published_prefix_changed"
        );
        assert_eq!(repair["diagnostic"]["conflicts"][0]["firstDifference"], 0);
        assert!(!repair["diagnostic"].to_string().contains("확정된 본문"));
    }

    #[test]
    fn omp_invalid_final_body_cannot_authorize_removal_of_published_text() {
        let mut mapper = Mapper::new("omp", "omp");
        mapper.map(&json!({"type":"message_update","messageId":"message",
            "message":{"role":"assistant"},"assistantMessageEvent":{
                "type":"text_delta","contentIndex":0,"delta":"보존할 본문"}}));
        let events = mapper.map(&json!({"type":"message_end","messageId":"message",
            "message":{"role":"assistant","content":[{"type":"text","text":null}]}}));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], "timeline");
        assert_eq!(events[0]["item"]["type"], "error");
        assert_eq!(
            events[0]["item"]["metadata"]["reason"],
            "invalid_authoritative_message"
        );
    }
}
