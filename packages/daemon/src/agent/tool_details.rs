//! A collapsed card carries only what it actually displays. Never put the full
//! result in a connection cache: the timeline already owns the canonical item.
use serde_json::Value;

/// Clone the envelope without first copying (and then dropping) large bodies.
fn without(value: &Value, omitted: &[&str]) -> Value {
    Value::Object(
        value
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, _)| !omitted.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

fn body_fields(detail: &Value) -> &'static [&'static str] {
    match detail["type"].as_str() {
        Some("shell") => &["output"],
        Some("read" | "write") => &["content"],
        Some("edit") => &["unifiedDiff", "oldString", "newString"],
        Some("search") => &["content", "filePaths", "webResults", "annotations"],
        Some("fetch") => &["result", "codeText"],
        Some("sub_agent") => &["log", "actions"],
        Some("plain_text") => &["text"],
        Some("worktree_setup") => &["log", "commands"],
        Some("unknown") => &["input", "output"],
        _ => &[],
    }
}

fn has_body(detail: &Value, fields: &[&str]) -> bool {
    fields.iter().any(|&key| match &detail[key] {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    })
}

fn eval_images(output: &Value) -> Value {
    let images: Vec<_> = output["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "image")
        .cloned()
        .collect();
    let mut preview = Value::Null;
    if !images.is_empty() {
        preview["content"] = Value::Array(images);
    } else if let Some(images) = output["details"]["images"]
        .as_array()
        .filter(|i| !i.is_empty())
    {
        preview["details"]["images"] = Value::Array(images.clone());
    }
    preview
}

// Match the badge's bounded lookback, including progress written with CR.
fn shell_progress(output: &str) -> &str {
    // 120 display characters × fourfold whitespace allowance × UTF-8 width.
    let start = output.ceil_char_boundary(output.len().saturating_sub(120 * 4 * 4));
    output[start..]
        .trim_end()
        .rsplit(['\r', '\n'])
        .next()
        .unwrap_or_default()
}

/// `None` keeps the normal item, including inline answers, agent messages,
/// plans and previews that are already backed by a journal reference.
pub(crate) fn preview(item: &Value) -> Option<Value> {
    if item["type"] != "tool_call" || item["callId"].as_str()?.is_empty() {
        return None;
    }
    let metadata = &item["metadata"];
    let detail = &item["detail"];
    let name = item["name"].as_str().unwrap_or_default().trim();
    let fields = body_fields(detail);
    if fields.is_empty()
        || metadata["toolDetailDeferred"] == true
        || item["agentMessage"].is_object()
        || name.eq_ignore_ascii_case("speak")
        || matches!(
            metadata["source"].as_str(),
            Some("omp_btw" | "omp_btw_inject")
        )
    {
        return None;
    }
    let path = match detail["type"].as_str() {
        Some("write") => detail["filePath"].as_str(),
        Some("unknown") if name.eq_ignore_ascii_case("write") => detail["input"]["path"].as_str(),
        _ => None,
    };
    if path
        .and_then(|p| p.split_once("://"))
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("agent"))
    {
        return None;
    }
    let changes = metadata["ompFileChanges"].as_array();
    // TodoWrite's input becomes a task list. PSESS badges also use the
    // original inputs to identify target agents, workspaces and viewports.
    let keep_input = detail["type"] == "unknown"
        && (detail["input"]["todos"].is_array()
            || ((name.contains('.') || name.contains("__"))
                && psess_protocol::helpers::psess_tool_leaf_name(name).is_some()));
    let error = &item["error"];
    let error_text = error.as_str().or_else(|| error["content"].as_str());
    let long_error = error_text.filter(|text| text.len() > 512);
    if !has_body(detail, if keep_input { &["output"] } else { fields })
        && long_error.is_none()
        && !changes.is_some_and(|cards| {
            cards
                .iter()
                .any(|card| has_body(&card["detail"], body_fields(&card["detail"])))
        })
    {
        return None;
    }

    let mut slim = without(detail, fields);
    match detail["type"].as_str() {
        Some("shell") if matches!(item["status"].as_str(), Some("running" | "executing")) => {
            if let Some(output) = detail["output"].as_str() {
                slim["output"] = Value::from(shell_progress(output));
            }
        }
        Some("unknown") => {
            slim["input"] = Value::Null;
            slim["output"] = Value::Null;
            if name.eq_ignore_ascii_case("eval") {
                if let Some(title) = detail["input"]["title"].as_str() {
                    slim["input"]["title"] = Value::from(title);
                }
                slim["output"] = eval_images(&detail["output"]);
            } else if keep_input {
                slim["input"] = detail["input"].clone();
            }
        }
        Some("sub_agent") => slim["log"] = Value::from(""),
        Some("worktree_setup") => {
            slim["log"] = Value::from("");
            slim["commands"] = Value::Array(Vec::new());
        }
        _ => {}
    }
    let mut meta = without(metadata, &["ompFileChanges", "subagentLog"]);
    if let Some(cards) = changes {
        meta["ompFileChanges"] = Value::Array(
            cards
                .iter()
                .map(|card| {
                    let mut summary = without(card, &["detail"]);
                    let detail = &card["detail"];
                    summary["detail"] = without(detail, body_fields(detail));
                    summary
                })
                .collect(),
        );
    }
    meta["toolDetailDeferred"] = Value::Bool(true);
    let mut projected = without(item, &["metadata", "detail", "error"]);
    projected["metadata"] = meta;
    projected["detail"] = slim;
    if let Some(text) = long_error {
        let summary = Value::from(&text[..text.floor_char_boundary(512)]);
        if error.is_object() {
            projected["error"] = without(error, &["content"]);
            projected["error"]["content"] = summary;
        } else {
            projected["error"] = summary;
        }
    } else if let Some(error) = item.get("error") {
        projected["error"] = error.clone();
    }
    Some(projected)
}

pub(super) fn display_item(item: &Value, lazy: bool) -> Value {
    if lazy && let Some(summary) = preview(item) {
        return summary;
    }
    crate::activity::fork::display_item(item)
}

pub(crate) fn child_message(message: &Value, lazy: bool) -> Value {
    let payload = &message["payload"];
    if lazy && let Some(summary) = preview(&payload["item"]) {
        let mut result = without(message, &["payload"]);
        result["payload"] = without(payload, &["item"]);
        result["payload"]["item"] = summary;
        return result;
    }
    message.clone()
}
