//! Portable chat history is model context, not operator input.

use super::{handoff, str_field, tool_entry, usage_only, utf16_len, utf16_prefix, utf16_suffix};
use crate::agent::timeline::Timeline;
use crate::providers::prompt::is_chat_history;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::VecDeque;

const OPEN: &str = "<chat-history-summary>\nChat history from a previous PSESS agent.";
const CLOSE: &str = "\n</chat-history-summary>";
const OMITTED: &str = "[Earlier chat history omitted]\n";
const TRUNCATED: &str = "\n[Message truncated]\n";
const LIMIT: usize = 100_000;

fn attachment(text: String) -> Value {
    let mut value = json!({"type":"text","mimeType":"text/plain","contextKind":"chat_history","title":"Chat history"});
    value["text"] = Value::String(text);
    value
}

/// Native journals flatten the blocks with zero, one (Codex) or two (OMP,
/// Claude) newlines. Only recognize the complete, leading PSESS envelope.
/// Older forks could themselves contain a previous fork's envelope.
pub(crate) fn history_parts(text: &str) -> Option<(&str, &str)> {
    let mut rest = text.strip_prefix(OPEN)?;
    if !rest.starts_with('\n') {
        return None;
    }
    let mut depth = 1;
    loop {
        let (body, after) = rest.split_once(CLOSE)?;
        depth += body.matches(OPEN).count();
        depth -= 1;
        if depth == 0 {
            let history = &text[..text.len() - after.len()];
            let prompt = after
                .strip_prefix("\n\n")
                .or_else(|| after.strip_prefix('\n'))
                .unwrap_or(after);
            return Some((history, prompt));
        }
        rest = after;
    }
}

/// Recover the attachment from a provider echo or a pre-separation checkpoint.
/// An explicit attachment list already represents a projected message.
pub(crate) fn project_legacy(item: &mut Value) -> bool {
    if item.get("attachments").is_some() {
        return false;
    }
    let Some(Value::String(text)) = item.get_mut("text") else {
        return false;
    };
    let Some((history, prompt)) = history_parts(text) else {
        return false;
    };
    let end = history.len();
    let prompt = text.split_off(text.len() - prompt.len());
    text.truncate(end);
    let history = std::mem::replace(text, prompt);
    item["attachments"] = Value::Array(vec![attachment(history)]);
    true
}

/// A future fork needs the original context, but a transcript only needs its pill.
pub(crate) fn display_item(item: &Value) -> Value {
    let Some(attachments) = item["attachments"]
        .as_array()
        .filter(|a| item["type"] == "user_message" && a.iter().any(is_chat_history))
    else {
        return item.clone();
    };
    let labels = attachments.iter().map(|block| {
        if is_chat_history(block) {
            json!({"type":"text","contextKind":"chat_history","title":block["title"].as_str().unwrap_or("Chat history")})
        } else {
            block.clone()
        }
    }).collect();
    let mut fields = item
        .as_object()
        .unwrap()
        .iter()
        .filter(|(key, _)| *key != "attachments")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<serde_json::Map<_, _>>();
    fields.insert("attachments".into(), Value::Array(labels));
    Value::Object(fields)
}

pub(crate) fn build_projected_fork_context(input: &Value, timeline: &Timeline) -> Result<Value> {
    let boundary = input.get("cursorBoundary").filter(|v| !v.is_null());
    let cursor = boundary
        .and_then(|b| b.get("cursor"))
        .filter(|v| !v.is_null());
    let message_id = input["boundaryMessageId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if (cursor.is_some() || message_id.is_some())
        && let Some(boundary) = boundary
        && boundary["cursor"]["epoch"] != boundary["timelineEpoch"]
    {
        bail!("Selected timeline position is no longer available.");
    }
    let through = if let Some(cursor) = cursor {
        Some(
            cursor["seq"]
                .as_i64()
                .context("Selected timeline position is no longer available.")?,
        )
    } else if let Some(id) = message_id {
        let mut found = None;
        timeline.scan_fork_rows(None, |row| {
            let item = &row["item"];
            if item["type"] == "assistant_message" && item["messageId"] == id && !usage_only(item) {
                found = Some(row["seqEnd"].as_i64().context("Invalid fork sequence")?);
                return Ok(false);
            }
            Ok(true)
        })?;
        Some(found.context("Selected assistant message is no longer available.")?)
    } else {
        None
    };
    let count = timeline.fork_count(through)?;
    let mut result = json!({"itemCount":count,"boundaryCursor":cursor,"boundaryMessageId":message_id,"attachment":null});
    if input["structuredHandoff"] == true {
        result["handoff"] = handoff::sections(timeline, through)?;
        return Ok(result);
    }
    let mut text = OPEN.to_owned();
    for (field, label) in [("agentTitle", "Source agent"), ("cwd", "Source directory")] {
        let value = str_field(input, field).trim();
        if !value.is_empty() {
            text.push('\n');
            text.push_str(label);
            text.push_str(": ");
            text.push_str(&utf16_prefix(value, 1000));
        }
    }
    text.push_str("\n\n");
    let mut tail = Tail {
        entries: VecDeque::new(),
        remaining: LIMIT - utf16_len(&text) - CLOSE.len(),
        omitted: false,
    };
    timeline.scan_fork_rows(through, |row| tail.push_item(&row["item"]))?;
    if tail.omitted {
        text.push_str(OMITTED);
    }
    if tail.entries.is_empty() {
        text.push_str("No chat history to display.");
    }
    for (index, entry) in tail.entries.iter().enumerate() {
        if index != 0 {
            text.push('\n');
        }
        text.push_str(entry);
    }
    text.push_str(CLOSE);
    result["attachment"] = attachment(text);
    Ok(result)
}

/// Read newest first. Do not reserve the omission notice until a visible
/// entry actually overflows: an exact fit must retain the entire conversation.
struct Tail {
    entries: VecDeque<String>,
    remaining: usize,
    omitted: bool,
}

impl Tail {
    fn push_item(&mut self, item: &Value) -> Result<bool> {
        match str_field(item, "type") {
            "user_message" => {
                let text = str_field(item, "text").trim();
                let history = item["attachments"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|a| is_chat_history(a))
                    .filter_map(|a| a["text"].as_str())
                    .rev();
                if (!text.is_empty() || history.clone().next().is_none())
                    && !self.push("[User] ", text)
                {
                    return Ok(false);
                }
                for previous in history {
                    // Inherited context precedes the prompt, without nesting wrappers.
                    let body = previous
                        .strip_prefix(OPEN)
                        .and_then(|s| s.strip_suffix(CLOSE))
                        .and_then(|s| s.split_once("\n\n"))
                        .map_or(previous, |(_, body)| body);
                    if !self.push_history(body) {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            "assistant_message" => {
                let text = str_field(item, "text").trim();
                Ok(text.is_empty() || self.push("[Assistant] ", text))
            }
            "tool_call" => {
                let (label, body) = tool_entry(item, false)?;
                Ok((body.is_empty() || self.push("", body)) && self.push("", label))
            }
            _ => Ok(true),
        }
    }

    fn push_history(&mut self, body: &str) -> bool {
        let space = self
            .remaining
            .saturating_sub(usize::from(!self.entries.is_empty()));
        if space > OMITTED.len() && body.len() > space && body.encode_utf16().nth(space).is_some() {
            let tail = utf16_suffix(body, space - OMITTED.len());
            let tail = tail.split_once('\n').map_or(tail, |(_, complete)| complete);
            self.omitted = true;
            self.entries.push_front(tail.to_owned());
            return false;
        }
        self.push("", body)
    }

    fn push<'a>(&mut self, label: &str, text: impl Into<std::borrow::Cow<'a, str>>) -> bool {
        let text = text.into();
        let cost = label.len()
            + text.encode_utf16().take(self.remaining + 1).count()
            + usize::from(!self.entries.is_empty());
        if cost <= self.remaining {
            self.entries.push_front(if label.is_empty() {
                text.into_owned()
            } else {
                format!("{label}{text}")
            });
            self.remaining -= cost;
            return true;
        }
        self.omitted = true;
        if self.entries.is_empty() {
            self.truncate(label, &text);
        } else {
            while self.remaining < OMITTED.len() {
                let oldest = self.entries.pop_front().unwrap();
                self.remaining += utf16_len(&oldest) + usize::from(!self.entries.is_empty());
                if self.entries.is_empty() {
                    self.truncate("", &oldest);
                    break;
                }
            }
        }
        false
    }

    fn truncate(&mut self, label: &str, text: &str) {
        let available = self.remaining - OMITTED.len() - TRUNCATED.len();
        let head = available.div_ceil(2);
        let start = utf16_prefix(text, head - label.len());
        let end = utf16_suffix(text, available - head);
        self.entries
            .push_back(format!("{label}{start}{TRUNCATED}{end}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::build_fork_context;
    use crate::agent::notifications::{prepare_agent_message, project_agent_messages};
    use crate::providers::prompt;

    fn history() -> String {
        format!("{OPEN}\nSource agent: First\n\n[User] earlier\n[Assistant] old answer{CLOSE}")
    }

    #[test]
    fn fork_separates_submissions_and_provider_echoes_without_changing_model_context() -> Result<()>
    {
        let previous = history();
        for operator in ["새 질문\n두 번째 줄", ""] {
            let blocks = prompt::build(operator, &[], &[attachment(previous.clone())]);
            let (blocks, _) = prepare_agent_message(blocks, None, Some("id"))?;
            assert_eq!(prompt::submitted_text(&blocks)?, operator);
            let model = prompt::to_acp_blocks(&blocks)?;
            assert_eq!(model[0]["text"], previous);
            if !operator.is_empty() {
                assert_eq!(model[1]["text"], operator);
            }
            for separator in ["", "\n", "\n\n"] {
                let text = model
                    .iter()
                    .map(|b| b["text"].as_str().unwrap())
                    .collect::<Vec<_>>()
                    .join(separator);
                let items = project_agent_messages(
                    &json!({"type":"user_message","text":text,"messageId":"m"}),
                );
                let event = crate::agent::serialize_stream_event(
                    &json!({"type":"timeline","provider":"omp","item":items[0]}),
                )
                .unwrap();
                assert_eq!(event["item"]["text"], operator);
                assert_eq!(event["item"]["messageId"], "m");
                assert_eq!(event["item"]["attachments"][0]["title"], "Chat history");
                assert!(!event.to_string().contains("old answer"));
                assert_eq!(items[0]["attachments"][0]["text"], previous);
            }
        }
        Ok(())
    }

    #[test]
    fn fork_reopens_legacy_rows_without_expanding_history_or_hiding_quoted_text() -> Result<()> {
        let previous = history();
        let quote = format!("{previous}\n\nquoted verbatim");
        let (protected, _) = prepare_agent_message(json!(quote), None, Some("quote"))?;
        let mut timeline = Timeline::new();
        timeline.append(
            json!({"type":"user_message","text":format!("{previous}actual prompt")}),
            &Value::Null,
        );
        timeline.append(
            project_agent_messages(&json!({"type":"user_message","text":protected})).remove(0),
            &Value::Null,
        );
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("timeline.sqlite3");
        timeline.persist(&path, "chat")?;
        let saved = Timeline::open_saved(&path, "chat")?;
        let items = saved.all_items()?;
        assert_eq!(items[0]["text"], "actual prompt");
        assert_eq!(items[0]["attachments"][0]["text"], previous);
        assert_eq!(items[1]["text"], quote);
        assert_eq!(
            saved.search(&json!({"query":"old answer"}))?["locations"],
            json!([{"seq":2,"role":"user","count":1}])
        );
        for literal in [
            format!("see {previous}"),
            format!("{OPEN}\nunfinished"),
            format!("<chat-history-summary>\nexample{CLOSE}"),
        ] {
            let item = json!({"type":"user_message","text":literal});
            assert_eq!(project_agent_messages(&item), [item]);
        }
        Ok(())
    }

    #[test]
    fn fork_budget_keeps_exact_fit_and_truncates_only_after_visible_overflow() -> Result<()> {
        let overhead = utf16_len(OPEN) + 2 + "[User] ".len() + CLOSE.len();
        let exact = format!("{}끝", "x".repeat(LIMIT - overhead - 1));
        for older in [
            json!({"type":"reasoning","text":"hidden"}),
            json!({"type":"user_message","text":"older"}),
        ] {
            let result = build_fork_context(&json!({"rows":[
                {"seq":1,"item":older},
                {"seq":2,"item":{"type":"user_message","text":exact}}
            ]}))?;
            let text = result["attachment"]["text"].as_str().unwrap();
            assert_eq!(utf16_len(text), LIMIT);
            assert_eq!(text.contains(OMITTED), older["type"] == "user_message");
            assert_eq!(text.contains(TRUNCATED), older["type"] == "user_message");
            assert!(text.ends_with(&format!("끝{CLOSE}")));
        }
        Ok(())
    }

    #[test]
    fn fork_boundary_keeps_tool_details_in_order_and_excludes_later_inputs() -> Result<()> {
        let mut input = json!({"rows":[
            {"seq":1,"item":{"type":"user_message","text":"before"}},
            {"seq":2,"item":{"type":"tool_call","name":"task","detail":{"type":"sub_agent","description":"check   it","log":"result"}}},
            {"seq":3,"item":{"type":"assistant_message","text":"done","messageId":"anchor"}},
            {"seq":4,"item":{"type":"user_message","text":"later"}}
        ],"boundaryMessageId":"missing","cursorBoundary":{"timelineEpoch":"e","cursor":{"epoch":"e","seq":3}}});
        let result = build_fork_context(&input)?;
        assert_eq!(
            result["attachment"]["text"],
            format!("{OPEN}\n\n[User] before\n[Task] check it\nresult\n[Assistant] done{CLOSE}")
        );
        assert_eq!(result["itemCount"], 3);
        input["boundaryMessageId"] = json!("anchor");
        input["cursorBoundary"]["cursor"]["epoch"] = json!("stale");
        assert!(
            build_fork_context(&input)
                .unwrap_err()
                .to_string()
                .contains("no longer available")
        );
        Ok(())
    }
}
