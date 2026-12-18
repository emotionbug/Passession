//! Port of `chat_controller.dart` merge helpers and `_TimelineFold`
//! (types/stream.ts reduceTimelineEvent as a resumable left fold).

use super::json::*;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;
use std::rc::Rc;

/// stream.ts mergeAgentToolCallStatus: failure is sticky, a completed call is
/// never reopened, and cancellation only wins over a running call.
pub fn merge_tool_call_status(existing: &str, incoming: &str) -> &'static str {
    if existing == "failed" || incoming == "failed" {
        return "failed";
    }
    if existing == "canceled" {
        return "canceled";
    }
    if incoming == "canceled" {
        return if existing == "completed" {
            "completed"
        } else {
            "canceled"
        };
    }
    if existing == "completed" || incoming == "completed" {
        return "completed";
    }
    "running"
}

fn merge_unknown_value<'a>(existing: &'a Value, incoming: &'a Value) -> &'a Value {
    if incoming.is_null() || (!non_empty_map(incoming) && non_empty_map(existing)) {
        existing
    } else {
        incoming
    }
}

// Keep insertion order, but only copy the winning value. A tool update
// often replaces a large output; computed fields get their original slot
// without first cloning both versions of the field.
fn overlay_fields(existing: &Value, incoming: &Value, computed: &[&str]) -> JsonMap {
    let old = map(existing);
    let new = map(incoming);
    let mut fields = JsonMap::with_capacity(old.len().max(new.len()));
    for (key, value) in old.iter().chain(new) {
        if fields.contains_key(key) {
            continue;
        }
        let value = if computed.contains(&key.as_str()) {
            Value::Null
        } else {
            new.get(key).unwrap_or(value).clone()
        };
        fields.insert(key.clone(), value);
    }
    fields
}

/// stream.ts mergeToolCallDetail: a typed detail is never replaced by an
/// `unknown` one; same-typed details merge field by field.
pub fn merge_tool_call_detail(existing: &Value, incoming: &Value) -> Value {
    let incoming_map = map(incoming);
    let existing_map = map(existing);
    if incoming_map.is_empty() {
        return Value::Object(existing_map.clone());
    }
    let from = get(existing, "type");
    let to = get(incoming, "type");
    if from == "unknown" && to != "unknown" {
        return incoming.clone();
    }
    if to == "unknown" && from != "unknown" && !existing_map.is_empty() {
        return existing.clone();
    }
    if from == "unknown" && to == "unknown" {
        return json!({
            "type": "unknown",
            "input": merge_unknown_value(get(existing, "input"), get(incoming, "input")),
            "output": merge_unknown_value(get(existing, "output"), get(incoming, "output")),
        });
    }
    if from == to {
        return Value::Object(overlay_fields(existing, incoming, &[]));
    }
    incoming.clone()
}

/// stream.ts mergeAgentToolCallItem: a later update for the same call.
pub fn merge_tool_call_item(existing: &Value, incoming: &Value) -> Value {
    let status = merge_tool_call_status(
        str_or(get(existing, "status"), "running"),
        str_or(get(incoming, "status"), "running"),
    );
    let mut merged = overlay_fields(
        existing,
        incoming,
        &["status", "error", "detail", "metadata"],
    );
    merged.insert("status".into(), Value::String(status.into()));
    let error = if status == "failed" {
        let incoming_error = get(incoming, "error");
        let existing_error = get(existing, "error");
        if !incoming_error.is_null() {
            incoming_error.clone()
        } else if !existing_error.is_null() {
            existing_error.clone()
        } else {
            json!({"message": "Tool call failed"})
        }
    } else {
        Value::Null
    };
    merged.insert("error".into(), error);
    merged.insert(
        "detail".into(),
        merge_tool_call_detail(get(existing, "detail"), get(incoming, "detail")),
    );
    let existing_metadata = get(existing, "metadata");
    let incoming_metadata = get(incoming, "metadata");
    let metadata = if !incoming_metadata.is_object() {
        existing_metadata.clone()
    } else if !existing_metadata.is_object() {
        incoming_metadata.clone()
    } else {
        Value::Object(overlay_fields(existing_metadata, incoming_metadata, &[]))
    };
    merged.insert("metadata".into(), metadata);
    Value::Object(merged)
}

fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let c = byte as char;
        if c.is_ascii_alphanumeric() || "-_.!~*'()".contains(c) {
            out.push(c);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// stream.ts agentToolCallIdentity: a call id is scoped to its turn.
fn tool_identity(call_id: &Value, turn_id: &Value) -> String {
    let call = str_of(call_id);
    match turn_id.as_str() {
        Some(turn) if !turn.is_empty() => {
            format!("turn:{}/{}", encode_component(turn), encode_component(call))
        }
        _ => call.to_owned(),
    }
}

/// types/stream.ts reduceTimelineEvent as a resumable left fold over the
/// stored rows: live rows only ever append, so a streamed chunk folds into the
/// projection without refolding the whole history.
#[derive(Default)]
pub struct TimelineFold {
    pub entries: Vec<Rc<Value>>,
    tools: HashMap<String, usize>,
    plugins: HashMap<String, usize>,
    users: HashMap<String, usize>,
    /// Earlier entries cannot contain another unsettled compaction marker.
    compaction_from: usize,
    /// The newest task list (`todo`) entry.
    todo: Option<usize>,
    /// How many stored rows are folded in.
    pub consumed: usize,
}

pub(super) fn out_of_band(entry: &Value) -> bool {
    entry["item"]["metadata"]["outOfBand"] == true
}

/// Consecutive chunks cover consecutive sequences: their ranges coalesce.
fn append_ranges(joined: &mut Vec<Value>, next: &Value) {
    for range in list(next) {
        let start = int_of(get(range, "startSeq"));
        let end = int_of(get(range, "endSeq"));
        let extend = joined.last().is_some_and(|last| {
            start >= int_of(get(last, "startSeq")) && start <= int_of(get(last, "endSeq")) + 1
        });
        if extend {
            let last = joined.last_mut().expect("checked above");
            if end > int_of(get(last, "endSeq")) {
                last["endSeq"] = Value::from(end);
            }
        } else {
            joined.push(range.clone());
        }
    }
}

/// Accumulate interleaved source ranges in place. Only a snapshot still
/// displayed by a reader requires copying the previous range vector.
fn grow<'a>(previous: &'a mut Rc<Value>, row: &Value) -> &'a mut JsonMap {
    let entry = Rc::make_mut(previous)
        .as_object_mut()
        .expect("projected row");
    entry.insert("seqEnd".into(), get(row, "seqEnd").clone());
    if !get(row, "timestamp").is_null() {
        entry.insert("timestamp".into(), get(row, "timestamp").clone());
    }
    let ranges = entry.entry("sourceSeqRanges").or_insert_with(|| json!([]));
    if !ranges.is_array() {
        *ranges = json!([]);
    }
    append_ranges(
        ranges.as_array_mut().expect("range array"),
        get(row, "sourceSeqRanges"),
    );
    entry
}

fn with_item(row: &Value, item: Value) -> Value {
    let mut fields = map(row)
        .iter()
        .filter(|(key, _)| *key != "item")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<JsonMap>();
    fields.insert("item".into(), item);
    Value::Object(fields)
}

fn replace_item(previous: &mut Rc<Value>, item: Value) {
    if let Some(unique) = Rc::get_mut(previous) {
        unique["item"] = item;
    } else {
        // Don't clone the previous item just to discard it in a shared snapshot.
        *previous = Rc::new(with_item(previous, item));
    }
}

fn update_item(previous: &mut Rc<Value>, row: &Value, item: Value) {
    replace_item(previous, item);
    let entry = grow(previous, row);
    if !get(row, "turnId").is_null() {
        entry.insert("turnId".into(), get(row, "turnId").clone());
    }
}

fn append_text(previous: &mut Rc<Value>, row: &Value, chunk: &str) {
    let entry = grow(previous, row);
    if !get(row, "turnId").is_null() {
        entry.insert("turnId".into(), get(row, "turnId").clone());
    }
    let item = entry
        .get_mut("item")
        .and_then(Value::as_object_mut)
        .expect("text item");
    if let Some(request) = row["item"].get("ompRequest") {
        item.insert("ompRequest".into(), request.clone());
    }
    match item.get_mut("text") {
        Some(Value::String(text)) => text.push_str(chunk),
        _ => {
            item.insert("text".into(), Value::String(chunk.to_owned()));
        }
    }
}

impl TimelineFold {
    pub fn reset(&mut self) {
        self.entries.clear();
        self.tools.clear();
        self.plugins.clear();
        self.users.clear();
        self.compaction_from = 0;
        self.todo = None;
        self.consumed = 0;
    }

    /// The newest task list (`todo`) entry folded in.
    pub fn latest_todo(&self) -> Option<&Rc<Value>> {
        self.todo.map(|index| &self.entries[index])
    }

    /// Forgets the oldest `count` entries. Every one of the `rows` stored rows
    /// that remain is already folded in. A later update for a forgotten tool
    /// call, plugin card or prompt starts a new entry.
    pub(super) fn drop_front(&mut self, count: usize, rows: usize) {
        self.entries.drain(..count);
        self.compaction_from = self.compaction_from.saturating_sub(count);
        self.entries.shrink_to(rows.saturating_mul(2));
        for indexes in [&mut self.tools, &mut self.plugins, &mut self.users] {
            indexes.retain(|_, index| match index.checked_sub(count) {
                Some(kept) => {
                    *index = kept;
                    true
                }
                None => false,
            });
            indexes.shrink_to(rows.saturating_mul(2));
        }
        self.todo = self.todo.and_then(|index| index.checked_sub(count));
        self.consumed = rows;
    }

    pub(super) fn add(&mut self, host_id: &str, agent_id: &str, source: &Rc<Value>) {
        let row = source.as_ref();
        let item = get(row, "item");
        let kind = str_of(get(item, "type"));
        let mut next_item = None;
        match kind {
            "tool_call" => {
                let identity = tool_identity(get(item, "callId"), get(row, "turnId"));
                if let Some(&index) = self.tools.get(&identity) {
                    let previous = &mut self.entries[index];
                    let merged = merge_tool_call_item(get(previous, "item"), item);
                    replace_item(previous, merged);
                    let entry = grow(previous, row);
                    // A tool retains the original turn, including its absence.
                    if entry.get("turnId").is_some_and(Value::is_null) {
                        entry.remove("turnId");
                    }
                    return;
                }
                self.tools.insert(identity, self.entries.len());
                if item.get("error").is_none()
                    || (item["status"] != "failed" && !item["error"].is_null())
                {
                    let mut normalized = item.clone();
                    normalized["error"] = Value::Null;
                    next_item = Some(normalized);
                }
            }
            "plugin" => {
                let identity = format!(
                    "{}/{}",
                    value_text(get(item, "pluginId")),
                    value_text(get(item, "id"))
                );
                if let Some(&index) = self.plugins.get(&identity) {
                    update_item(&mut self.entries[index], row, item.clone());
                    return;
                }
                self.plugins.insert(identity, self.entries.len());
            }
            "user_message" => {
                // A daemon row can carry inline image bytes, but only the local
                // composer may name a file in the client's content-addressed store.
                if list(get(item, "images"))
                    .iter()
                    .any(|image| image.get("blobId").is_some())
                {
                    let mut sanitized = item.clone();
                    if let Some(images) = sanitized["images"].as_array_mut() {
                        for image in images.iter_mut().filter_map(Value::as_object_mut) {
                            image.remove("blobId");
                        }
                    }
                    next_item = Some(sanitized);
                }
                // stream.ts produceUserMessage "existing": the daemon echoes a
                // prompt without its images/attachments; the sending composer kept them.
                if let Some(mut local) = super::composer_bridge::sent_attachments(
                    host_id,
                    agent_id,
                    str_of(get(item, "clientMessageId")),
                ) {
                    let mut m = map(next_item.as_ref().unwrap_or(item)).clone();
                    if list(get(item, "images")).is_empty() {
                        m.insert("images".into(), local["images"].take());
                    }
                    // The daemon may know the fork alone; keep the sender's other
                    // files in their original order without duplicating the history pill.
                    let remote = list(get(item, "attachments"));
                    if remote.is_empty()
                        || (remote.iter().all(|a| a["contextKind"] == "chat_history")
                            && list(&local["attachments"])
                                .iter()
                                .any(|a| a["contextKind"] == "chat_history"))
                    {
                        m.insert("attachments".into(), local["attachments"].take());
                    }
                    next_item = Some(Value::Object(m));
                }
                let id = {
                    let client = str_of(get(item, "clientMessageId"));
                    if client.is_empty() {
                        str_of(get(item, "messageId"))
                    } else {
                        client
                    }
                };
                if !id.is_empty() {
                    if let Some(&index) = self.users.get(id) {
                        // produceUserMessage "existing": the shown row keeps its text,
                        // time, images and attachments; the echo adds identity and seq.
                        let previous = self.entries[index].clone();
                        let shown = get(&previous, "item");
                        let mut merged_item = map(next_item.as_ref().unwrap_or(item)).clone();
                        merged_item.insert("text".into(), get(shown, "text").clone());
                        if !get(shown, "images").is_null() {
                            merged_item.insert("images".into(), get(shown, "images").clone());
                        }
                        if !get(shown, "attachments").is_null() {
                            merged_item
                                .insert("attachments".into(), get(shown, "attachments").clone());
                        }
                        let mut merged = with_item(row, Value::Object(merged_item));
                        let timestamp = if get(&previous, "timestamp").is_null() {
                            get(row, "timestamp").clone()
                        } else {
                            get(&previous, "timestamp").clone()
                        };
                        merged["timestamp"] = timestamp;
                        self.entries[index] = Rc::new(merged);
                        return;
                    }
                    self.users.insert(id.to_owned(), self.entries.len());
                }
            }
            "compaction"
                if matches!(
                    get(item, "status").as_str(),
                    Some("completed" | "failed" | "skipped")
                ) =>
            {
                // Any outcome settles the pending compaction marker.
                let pending = self.entries[self.compaction_from..]
                    .iter()
                    .position(|entry| {
                        let existing = get(entry, "item");
                        get(existing, "type") == "compaction"
                            && get(existing, "status") == "loading"
                    });
                if let Some(offset) = pending {
                    let index = self.compaction_from + offset;
                    self.compaction_from = index + 1;
                    let existing = get(&self.entries[index], "item");
                    let mut m = map(existing).clone();
                    m.insert("status".into(), get(item, "status").clone());
                    let trigger = if get(item, "trigger").is_null() {
                        get(existing, "trigger").clone()
                    } else {
                        get(item, "trigger").clone()
                    };
                    m.insert("trigger".into(), trigger);
                    let pre = if get(item, "preTokens").is_null() {
                        get(existing, "preTokens").clone()
                    } else {
                        get(item, "preTokens").clone()
                    };
                    m.insert("preTokens".into(), pre);
                    update_item(&mut self.entries[index], row, Value::Object(m));
                    return;
                }
                self.compaction_from = self.entries.len();
            }
            "assistant_message" | "reasoning" => {
                // A terminal OMP chunk can carry just the request facts.
                let closes_request = item.get("ompRequest").is_some();
                let text = str_of(get(item, "text"));
                let chunk = if text.contains('\r') {
                    Cow::Owned(text.replace('\r', ""))
                } else {
                    Cow::Borrowed(text)
                };
                if chunk.is_empty() && !closes_request {
                    return;
                }
                // Side activity doesn't close the foreground stream. Preserve the
                // first fragment's position and only claim its actual source ranges.
                if !out_of_band(row)
                    && let Some(previous) = self.entries.iter_mut().rev().find(|e| !out_of_band(e))
                {
                    let old = get(previous, "item");
                    let extend = get(old, "type") == kind
                        && previous["turnId"] == row["turnId"]
                        && old.get("ompRequest").is_none()
                        && old["metadata"].get("ompStreamMessageId")
                            == item["metadata"].get("ompStreamMessageId")
                        && (kind == "reasoning"
                            || get(item, "messageId").is_null()
                            || get(item, "messageId") == get(old, "messageId"));
                    if extend {
                        append_text(previous, row, &chunk);
                        return;
                    }
                }
                if chunk.trim().is_empty() && !closes_request {
                    return;
                }
                // Unchanged text is already in `row`; only rebuild the item
                // when carriage-return normalization allocated a replacement.
                if let Cow::Owned(clean) = chunk {
                    let mut fields = map(item)
                        .iter()
                        .filter(|(key, _)| *key != "text")
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect::<JsonMap>();
                    fields.insert("text".into(), Value::String(clean));
                    next_item = Some(Value::Object(fields));
                }
            }
            _ => {}
        }
        if kind == "todo" {
            self.todo = Some(self.entries.len());
        }
        self.entries.push(match next_item {
            Some(item) => Rc::new(with_item(row, item)),
            None => Rc::clone(source),
        });
    }
}

/// `'${value}'` interpolation for identity keys.
fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod streaming_fold_tests {
    use super::*;

    #[test]
    fn wire_images_cannot_reference_the_local_blob_store() {
        let mut fold = TimelineFold::default();
        fold.add(
            "host",
            "agent",
            &Rc::new(json!({"item": {"type": "user_message", "images": [
                {"blobId": "another-hosts-local-blob"},
                {"blobId": "some-other-blob", "data": "aW1hZ2U=", "mimeType": "image/png"}
            ]}})),
        );
        let images = &fold.entries[0]["item"]["images"];
        assert!(images[0].get("blobId").is_none());
        assert!(images[1].get("blobId").is_none());
        assert_eq!(images[1]["data"], "aW1hZ2U=");
    }

    fn chunk(seq: i64, text: &str, message: &str) -> Value {
        json!({
            "seqStart": seq,
            "seqEnd": seq,
            "turnId": "turn",
            "timestamp": format!("2026-11-07T00:00:{seq:02}Z"),
            "sourceSeqRanges": [{"startSeq": seq, "endSeq": seq}],
            "item": {"type": "assistant_message", "messageId": message, "text": text}
        })
    }

    #[test]
    fn omp_request_closes_streamed_reply_without_repeating_text_or_merging_thoughts() {
        let mut fold = TimelineFold::default();
        fold.add("host", "agent", &Rc::new(chunk(1, "already visible", "id")));
        let mut end = chunk(2, "", "id");
        end["item"]["ompRequest"] = json!({"totalTokens":22});
        fold.add("host", "agent", &Rc::new(end));
        assert_eq!(fold.entries.len(), 1);
        assert_eq!(fold.entries[0]["seqEnd"], 2);
        assert_eq!(fold.entries[0]["item"]["text"], "already visible");
        assert_eq!(fold.entries[0]["item"]["ompRequest"]["totalTokens"], 22);
        for seq in [3, 4] {
            let mut row = chunk(seq, "", "");
            row["item"] =
                json!({"type":"reasoning","text":"thought","ompRequest":{"totalTokens":seq}});
            fold.add("host", "agent", &Rc::new(row));
        }
        assert_eq!(fold.entries.len(), 3);
        assert_eq!(fold.entries[1]["item"]["ompRequest"]["totalTokens"], 3);
        assert_eq!(fold.entries[2]["item"]["ompRequest"]["totalTokens"], 4);
    }

    #[test]
    fn streaming_append_preserves_published_snapshot_and_source_ranges() {
        let mut fold = TimelineFold::default();
        fold.add("host", "agent", &Rc::new(chunk(1, "한", "message")));
        let published = fold.entries[0].clone();
        fold.add("host", "agent", &Rc::new(chunk(3, "\r글", "message")));
        fold.add(
            "host",
            "agent",
            &Rc::new(chunk(4, "\u{1f469}\u{200d}", "message")),
        );
        fold.add("host", "agent", &Rc::new(chunk(5, "\u{1f4bb}", "message")));

        assert_eq!(published["item"]["text"], "한");
        assert_eq!(published["seqEnd"], 1);
        let grown = &fold.entries[0];
        assert_eq!(grown["item"]["text"], "한글\u{1f469}\u{200d}\u{1f4bb}");
        assert_eq!(grown["seqStart"], 1);
        assert_eq!(grown["seqEnd"], 5);
        assert_eq!(grown["timestamp"], "2026-11-07T00:00:05Z");
        assert_eq!(
            grown["sourceSeqRanges"],
            json!([
                {"startSeq": 1, "endSeq": 1},
                {"startSeq": 3, "endSeq": 5}
            ])
        );
    }

    #[test]
    fn interleaved_tool_updates_preserve_published_ranges_and_turn() {
        let mut fold = TimelineFold::default();
        for seq in 1..=9 {
            let mut event = chunk(seq, "", "");
            event["item"] = json!({
                "type": "tool_call", "callId": format!("call-{}", seq % 2),
                "status": "running", "detail": {"type":"unknown", "input": {"seq":seq}}
            });
            fold.add("host", "agent", &Rc::new(event));
        }
        let before = fold.entries[0].clone();
        let mut done = chunk(11, "", "");
        done["item"] = json!({"type":"tool_call","callId":"call-1","status":"completed"});
        fold.add("host", "agent", &Rc::new(done));
        assert_eq!(before["item"]["status"], "running");
        assert_eq!(before["seqEnd"], 9);
        assert_eq!(list(&before["sourceSeqRanges"]).len(), 5);
        let after = &fold.entries[0];
        assert_eq!(after["item"]["status"], "completed");
        assert_eq!(after["item"]["detail"]["input"]["seq"], 9);
        assert_eq!(after["turnId"], "turn");
        assert_eq!(
            after["sourceSeqRanges"][5],
            json!({"startSeq":11,"endSeq":11})
        );
    }

    #[test]
    fn typed_tool_updates_keep_earlier_fields_and_never_reopen_a_failed_call() {
        let mut fold = TimelineFold::default();
        let first = Rc::new(json!({"seqStart":1,"seqEnd":1,"turnId":"t","item":{
            "type":"tool_call","callId":"one","status":"running","error":null,
            "detail":{"type":"bash","command":"build","output":"pending"},
            "metadata":{"cwd":"repo","attempt":1},"pluginField":[1,2]
        }}));
        fold.add("host", "agent", &first);
        for (seq, item) in [
            (
                2,
                json!({"type":"tool_call","callId":"one","status":"failed",
                "error":{"message":"build failed"},"detail":{"type":"bash","output":"failure"},
                "metadata":{"attempt":2}}),
            ),
            (
                3,
                json!({"type":"tool_call","callId":"one","status":"running",
                "detail":{"type":"unknown","output":"incomplete"}}),
            ),
        ] {
            fold.add(
                "host",
                "agent",
                &Rc::new(json!({"seqStart":seq,"seqEnd":seq,"turnId":"t","item":item})),
            );
        }
        let result = &fold.entries[0]["item"];
        assert_eq!(
            result["detail"],
            json!({"type":"bash","command":"build","output":"failure"})
        );
        assert_eq!(result["metadata"], json!({"cwd":"repo","attempt":2}));
        assert_eq!(result["pluginField"], json!([1, 2]));
        assert_eq!(result["status"], "failed");
        assert_eq!(result["error"]["message"], "build failed");
        assert_eq!(first["item"]["detail"]["output"], "pending");
    }

    #[test]
    fn compaction_outcomes_settle_in_order_across_history_cuts_and_replay() {
        let mut fold = TimelineFold::default();
        let marker = |seq, status| {
            json!({
                "seqStart":seq, "seqEnd":seq, "item":{"type":"compaction", "status":status}
            })
        };
        for (seq, status) in [
            (1, "completed"),
            (2, "loading"),
            (3, "loading"),
            (4, "failed"),
        ] {
            fold.add("host", "agent", &Rc::new(marker(seq, status)));
        }
        assert_eq!(fold.entries[1]["item"]["status"], "failed");
        fold.drop_front(1, 3);
        fold.add("host", "agent", &Rc::new(marker(5, "completed")));
        assert_eq!(fold.entries[1]["seqStart"], 3);
        assert_eq!(fold.entries[1]["seqEnd"], 5);
        fold.reset();
        fold.add("host", "agent", &Rc::new(marker(1, "loading")));
        fold.add("host", "agent", &Rc::new(marker(2, "skipped")));
        assert_eq!(fold.entries[0]["item"]["status"], "skipped");
    }

    #[test]
    fn omp_btw_interrupts_neither_the_text_nor_its_final_usage_chunk() {
        for kind in ["assistant_message", "reasoning"] {
            let mut fold = TimelineFold::default();
            let fragment = |seq, text, id| {
                let mut row = chunk(seq, text, id);
                row["item"]["type"] = json!(kind);
                row["item"]["metadata"] = json!({"ompStreamMessageId":id});
                row
            };
            let note = |seq| {
                Rc::new(json!({"seqStart":seq,"seqEnd":seq,
                "item":{"type":"notification","message":"/btw","metadata":{"outOfBand":true}}}))
            };
            let reply = Rc::new(json!({"seqStart":3,"seqEnd":3,"item":{
                "type":"tool_call","name":"BTW","callId":"side","status":"completed",
                "metadata":{"source":"omp_btw","outOfBand":true},"detail":{"type":"plain_text","text":"side answer"}
            }}));
            let original = Rc::new(fragment(1, "par", "a"));
            fold.add("host", "agent", &original);
            fold.add("host", "agent", &note(2));
            fold.add("host", "agent", &reply);
            fold.add("host", "agent", &Rc::new(fragment(4, "tial", "a")));
            fold.add("host", "agent", &note(5));
            let mut end = fragment(6, "", "a");
            end["item"]["ompRequest"] = json!({"totalTokens":23});
            fold.add("host", "agent", &Rc::new(end));
            assert_eq!(original["item"]["text"], "par");
            assert_eq!(fold.entries[0]["item"]["text"], "partial");
            assert_eq!(fold.entries[0]["item"]["ompRequest"]["totalTokens"], 23);
            assert_eq!(
                fold.entries[0]["sourceSeqRanges"],
                json!([
                    {"startSeq":1,"endSeq":1},{"startSeq":4,"endSeq":4},{"startSeq":6,"endSeq":6}
                ])
            );
            assert_eq!(fold.entries[2]["item"]["detail"]["text"], "side answer");
            fold.add("host", "agent", &Rc::new(fragment(7, "new", "b")));
            fold.add("host", "agent", &note(8));
            fold.add("host", "agent", &Rc::new(fragment(9, "different", "c")));
            assert_eq!(fold.entries[4]["item"]["text"], "new");
            assert_eq!(fold.entries[6]["item"]["text"], "different");
        }
    }

    #[test]
    fn a_new_turn_cannot_close_or_relabel_the_previous_turns_text() {
        for kind in ["assistant_message", "reasoning"] {
            let mut fold = TimelineFold::default();
            let mut first = chunk(1, "original", "shared");
            first["item"]["type"] = json!(kind);
            let mut next = chunk(2, "next", "shared");
            next["turnId"] = json!("autonomous");
            next["item"]["type"] = json!(kind);
            next["item"]["ompRequest"] = json!({"totalTokens": 42});
            let first = Rc::new(first);
            let next = Rc::new(next);
            fold.add("host", "agent", &first);
            fold.add("host", "agent", &next);
            assert_eq!(fold.entries[0], first);
            assert_eq!(fold.entries[1], next);
        }
    }

    #[test]
    fn distinct_message_identity_is_not_joined_by_batching() {
        let mut fold = TimelineFold::default();
        fold.add("host", "agent", &Rc::new(chunk(1, "first", "one")));
        fold.add("host", "agent", &Rc::new(chunk(2, "second", "two")));
        fold.add("host", "agent", &Rc::new(chunk(3, " continued", "two")));
        assert_eq!(
            fold.entries
                .iter()
                .map(|row| row["item"]["text"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["first", "second continued"]
        );
        assert_eq!(fold.entries[0]["seqEnd"], 1);
        assert_eq!(fold.entries[1]["seqStart"], 2);
        assert_eq!(fold.entries[1]["seqEnd"], 3);
    }
}
