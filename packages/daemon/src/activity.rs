use crate::agent::timeline::{Timeline, project_rows};
use anyhow::{Context, Result};
use serde_json::{Value, json};
#[path = "agent/timeline_presentation.rs"]
mod presentation;
pub use presentation::tool_display;

pub(crate) mod fork;
pub(crate) use fork::build_projected_fork_context;
mod handoff;
pub(crate) mod model;

pub(crate) fn utf16_prefix(text: &str, limit: usize) -> String {
    let mut units = 0;
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        if units + ch.len_utf16() > limit {
            break;
        }
        units += ch.len_utf16();
        end = index + ch.len_utf8();
    }
    text[..end].to_owned()
}
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}
fn utf16_suffix(text: &str, limit: usize) -> &str {
    let mut units = 0;
    let mut start = text.len();
    for (index, ch) in text.char_indices().rev() {
        if units + ch.len_utf16() > limit {
            break;
        }
        units += ch.len_utf16();
        start = index;
    }
    &text[start..]
}
fn projected(items: &[Value]) -> Vec<Value> {
    let rows: Vec<Value> = items
        .iter()
        .enumerate()
        .map(|(i, item)| json!({"seq":i+1,"timestamp":"","item":item}))
        .collect();
    project_rows(&rows)
}
fn push(entries: &mut Vec<Value>, text: String) {
    let mut entry = json!({});
    entry["text"] = Value::String(text);
    entries.push(entry);
}
fn str_field<'a>(value: &'a Value, field: &str) -> &'a str {
    value[field].as_str().unwrap_or("")
}
// A request can close after its text has already been published. Only the
// accounting row is invisible, not a tool or a message carrying both facts.
pub(crate) fn usage_only(item: &Value) -> bool {
    item["ompRequest"].is_object()
        && matches!(
            item["type"].as_str(),
            Some("assistant_message" | "reasoning")
        )
        && item["text"]
            .as_str()
            .is_none_or(|s| s.trim_start().is_empty())
}

/// The summary and optional follow-up are separate entries in activity and fork budgets.
fn tool_entry(item: &Value, include_external: bool) -> Result<(String, &str)> {
    let detail = &item["detail"];
    let (name, mut summary) = presentation::tool_label(item);
    let body = if item["agentMessage"].is_object() {
        str_field(&item["agentMessage"], "text")
    } else {
        let input = if detail["type"] == "unknown" {
            detail.get("input")
        } else {
            Some(&Value::Null)
        };
        if include_external
            && presentation::external_tool_name(str_field(item, "name"))
            && let Some(input) = input
        {
            summary = serde_json::to_string(input)?;
            if summary.encode_utf16().nth(400).is_some() {
                summary = utf16_prefix(&summary, 400) + "...";
            }
        } else {
            summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
            if summary.encode_utf16().nth(200).is_some() {
                summary = utf16_prefix(&summary, 197) + "...";
            }
        }
        if detail["type"] == "sub_agent" {
            str_field(detail, "log")
        } else {
            ""
        }
    };
    let label = if summary.is_empty() {
        format!("[{name}]")
    } else {
        format!("[{name}] {summary}")
    };
    Ok((label, body.trim()))
}

// Projected items have already been merged with their turn IDs available.
// Projecting them again without their row envelopes can join unrelated turns.
pub(crate) fn curate_projected<'a>(
    items: impl IntoIterator<
        Item = &'a Value,
        IntoIter: DoubleEndedIterator + ExactSizeIterator + Clone,
    >,
    options: &Value,
) -> Result<Vec<Value>> {
    let items = items.into_iter();
    let limit = options["maxItems"].as_f64().unwrap_or_default() as usize;
    let start = if limit > 0 && limit < items.len() {
        items
            .clone()
            .enumerate()
            .rev()
            .filter(|(_, item)| !usage_only(item))
            .nth(limit - 1)
            .map_or(0, |(index, _)| index)
    } else {
        0
    };
    let mut entries = vec![];
    for item in items.skip(start) {
        let kind = str_field(item, "type");
        if let Some(kinds) = options["includeKinds"].as_array()
            && !kinds.iter().any(|k| k == kind)
        {
            continue;
        }
        match kind {
            "user_message" => push(
                &mut entries,
                format!("[User] {}", str_field(item, "text").trim()),
            ),
            "assistant_message" | "reasoning" => {
                let text = str_field(item, "text").trim();
                if text.is_empty() {
                    continue;
                }
                let prefix = if kind == "reasoning" {
                    "[Thought] "
                } else if options["labelAssistantMessages"].as_bool() == Some(true) {
                    "[Assistant] "
                } else {
                    ""
                };
                push(&mut entries, format!("{prefix}{text}"));
            }
            "tool_call" => {
                let (summary, body) =
                    tool_entry(item, options["includeExternalToolInput"] != false)?;
                push(&mut entries, summary);
                if !body.is_empty() {
                    push(&mut entries, body.into());
                }
            }
            "todo" => {
                push(&mut entries, "[Tasks]".into());
                if let Some(items) = item["items"].as_array() {
                    for item in items {
                        push(
                            &mut entries,
                            format!(
                                "- [{}] {}",
                                if item["completed"].as_bool().unwrap_or(false) {
                                    "x"
                                } else {
                                    " "
                                },
                                str_field(item, "text")
                            ),
                        );
                    }
                }
            }
            "error" => push(
                &mut entries,
                format!("[Error] {}", str_field(item, "message")),
            ),
            "compaction" if item["status"] == "failed" => {
                push(&mut entries, "[Compaction failed]".into())
            }
            "compaction" if item["status"] == "skipped" => {
                push(&mut entries, "[Compaction skipped]".into())
            }
            "compaction" if item["trigger"] == "handoff" => {
                push(&mut entries, "[Handed off]".into())
            }
            "compaction" if item["trigger"] == "clear" => {
                push(&mut entries, "[Context cleared]".into())
            }
            "compaction" => push(&mut entries, "[Compacted]".into()),
            _ => {}
        }
    }
    Ok(entries)
}
pub fn curate(items: &[Value], options: &Value) -> Result<Vec<Value>> {
    let rows = projected(items);
    curate_projected(rows.iter().map(|r| &r["item"]), options)
}
pub fn build_fork_context(input: &Value) -> Result<Value> {
    let rows = input["rows"]
        .as_array()
        .context("Fork context requires timeline rows")?;
    Timeline::with_projected_rows(rows, |timeline| {
        build_projected_fork_context(input, timeline)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omp_request_closures_do_not_use_up_the_activity_tail() -> Result<()> {
        let items = [
            json!({"type":"user_message","text":"older"}),
            json!({"type":"assistant_message","text":"answer","ompRequest":{"totalTokens":12}}),
            json!({"type":"tool_call","callId":"t","name":"read","detail":{"type":"read","filePath":"src/main.rs"}}),
            json!({"type":"assistant_message","text":" \n","ompRequest":{"totalTokens":20}}),
            json!({"type":"reasoning","ompRequest":{"totalTokens":2}}),
        ];
        let options = json!({"maxItems":2});
        let expected = [
            json!({"text":"answer"}),
            json!({"text":"[Read] src/main.rs"}),
        ];
        assert_eq!(curate(&items, &options)?, expected);
        assert_eq!(curate_projected(&items, &options)?, expected);
        assert_eq!(
            curate_projected(&items, &json!({"maxItems":1}))?,
            &expected[1..]
        );
        Ok(())
    }

    #[test]
    fn omp_request_closure_cannot_move_a_message_fork_past_a_steer() -> Result<()> {
        let input = json!({"boundaryMessageId":"m","rows":[
            {"seq":1,"item":{"type":"assistant_message","messageId":"m","text":"answer"}},
            {"seq":2,"item":{"type":"user_message","text":"after the answer"}},
            {"seq":3,"item":{"type":"assistant_message","messageId":"m","text":"","ompRequest":{"totalTokens":20}}}
        ]});
        let fork = build_fork_context(&input)?;
        let text = fork["attachment"]["text"].as_str().unwrap();
        assert!(text.contains("[Assistant] answer"));
        assert!(!text.contains("after the answer"));
        Ok(())
    }
}
