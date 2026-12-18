//! Bounded, observation-only excerpts for the portable handoff editor.

use std::collections::VecDeque;

use crate::agent::timeline::Timeline;
use anyhow::Result;
use serde_json::{Value, json};

fn message(item: &Value) -> &str {
    item["text"].as_str().unwrap_or("").trim()
}

pub(super) fn sections(timeline: &Timeline, through: Option<i64>) -> Result<Value> {
    let mut goal = String::new();
    timeline.scan(&["user_message"], |row| {
        let text = message(&row["item"]);
        if !text.is_empty()
            && through.is_none_or(|seq| row["seqEnd"].as_i64().is_some_and(|end| end <= seq))
        {
            goal = excerpt(text, 1500);
            return Ok(false);
        }
        Ok(true)
    })?;
    let mut messages = VecDeque::with_capacity(5);
    let mut work = None;
    let mut todo = None;
    let mut files = VecDeque::<String>::with_capacity(8);
    let mut tests = VecDeque::with_capacity(4);
    timeline.scan_fork_rows(through, |row| {
        let item = &row["item"];
        match item["type"].as_str() {
            Some(kind @ ("user_message" | "assistant_message")) if !message(item).is_empty() => {
                if kind == "assistant_message" && work.is_none() {
                    work = Some(excerpt(message(item), 1900));
                }
                if messages.len() < 5 {
                    let role = if kind == "user_message" {
                        "User"
                    } else {
                        "Assistant"
                    };
                    messages.push_front(format!("[{role}] {}", excerpt(message(item), 660)));
                }
            }
            Some("todo") if todo.is_none() => {
                todo = item["items"].as_array().map(|tasks| {
                    tasks
                        .iter()
                        .filter(|task| task["completed"] != true && task["status"] != "completed")
                        .filter_map(|task| {
                            task["text"].as_str().filter(|line| !line.trim().is_empty())
                        })
                        .take(6)
                        .map(|line| format!("- [ ] {}", excerpt(line, 220)))
                        .collect::<Vec<_>>()
                        .join("\n")
                });
            }
            Some("tool_call") => {
                let detail = &item["detail"];
                match detail["type"].as_str() {
                    Some("edit" | "write") if item["status"] == "completed" => {
                        if let Some(path) = detail["filePath"].as_str().filter(|p| !p.is_empty())
                            && files.len() < 8
                            && !files.iter().any(|file| file == path)
                        {
                            // Extra patch input can include rejected hunks. Only use the
                            // completed tool's primary projected path, not raw patch bodies.
                            files.push_front(path.to_owned());
                        }
                    }
                    Some("shell") if tests.len() < 4 => {
                        if let Some(command) =
                            detail["command"].as_str().filter(|s| test_command(s))
                            && matches!(
                                item["status"].as_str(),
                                Some("completed" | "failed" | "canceled")
                            )
                        {
                            let outcome = if let Some(code) = detail["exitCode"].as_i64() {
                                format!("exit {code}")
                            } else {
                                item["status"].as_str().unwrap_or("").to_owned()
                            };
                            tests.push_front(format!("- {} ({outcome})", excerpt(command, 200)));
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(messages.len() < 5
            || work.is_none()
            || todo.is_none()
            || files.len() < 8
            || tests.len() < 4)
    })?;
    let files_tests = files
        .into_iter()
        .map(|path| format!("- {}", excerpt(&path, 120)))
        .chain(tests)
        .collect::<Vec<_>>()
        .join("\n");
    Ok(json!({
        "goal": goal,
        "work": work.unwrap_or_default(),
        "messages": messages.into_iter().collect::<Vec<_>>().join("\n\n"),
        "filesTests": files_tests,
        "unresolved": todo.unwrap_or_default(),
    }))
}

fn test_command(command: &str) -> bool {
    command.split([';', '&', '|', '\n']).any(|part| {
        let mut words = part.split_whitespace();
        match (words.next(), words.next()) {
            (Some("pytest" | "vitest" | "jest" | "ctest"), _) => true,
            (
                Some(
                    "cargo" | "go" | "swift" | "dotnet" | "npm" | "pnpm" | "yarn" | "bun"
                    | "gradle" | "./gradlew",
                ),
                Some("test"),
            ) => true,
            (Some("npm" | "pnpm" | "yarn" | "bun"), Some("run")) => words
                .next()
                .is_some_and(|s| s == "test" || s.starts_with("test:")),
            (Some("python" | "python3"), Some("-m")) => {
                matches!(words.next(), Some("pytest" | "unittest"))
            }
            _ => false,
        }
    })
}

fn excerpt(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    const MARK: &str = " […]";
    let end = text.floor_char_boundary(max - MARK.len());
    format!("{}{MARK}", text[..end].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_cursor_excludes_future_rows_and_does_not_disclose_tool_payloads() {
        let rows = json!([
            {"seq":1,"timestamp":"first","item":{"type":"user_message","text":"Ship the fix"}},
            {"seq":2,"timestamp":"next","item":{"type":"tool_call","callId":"edit","name":"edit","status":"completed","detail":{"type":"edit","filePath":"a.rs","unifiedDiff":"PRIVATE PATCH"}}},
            {"seq":3,"timestamp":"next","item":{"type":"tool_call","callId":"test","name":"bash","status":"failed","detail":{"type":"shell","command":"cargo test filter","exitCode":1,"output":"PRIVATE OUTPUT"}}},
            {"seq":4,"timestamp":"next","item":{"type":"todo","items":[{"text":"done task","completed":true},{"text":"remaining task","completed":false}]}},
            {"seq":5,"timestamp":"next","item":{"type":"assistant_message","messageId":"anchor","text":"Fixed the issue; checking tests"}},
            {"seq":6,"timestamp":"last","item":{"type":"user_message","text":"POST CURSOR"}}
        ]);
        let result = crate::activity::build_fork_context(&json!({
            "rows":rows,"boundaryMessageId":"anchor","structuredHandoff":true
        }))
        .unwrap();
        let brief = &result["handoff"];
        assert_eq!(brief["goal"], "Ship the fix");
        assert_eq!(brief["filesTests"], "- a.rs\n- cargo test filter (exit 1)");
        assert_eq!(brief["unresolved"], "- [ ] remaining task");
        let serialized = brief.to_string();
        assert!(!serialized.contains("POST CURSOR"));
        assert!(!serialized.contains("PRIVATE"));
    }

    #[test]
    fn handoff_uses_latest_todo_and_truncates_multibyte_text() {
        let items = [
            json!({"type":"todo","items":[{"text":"obsolete","completed":false}]}),
            json!({"type":"todo","items":[]}),
            json!({"type":"user_message","text":"인계".repeat(3000)}),
        ];
        let timeline = Timeline::seed(&json!({"items":items})).unwrap();
        let brief = sections(&timeline, None).unwrap();
        let goal = brief["goal"].as_str().unwrap();
        assert!(goal.len() <= 1500 && goal.ends_with(" […]"));
        assert_eq!(brief["unresolved"], "");
    }
}
