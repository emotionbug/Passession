//! Local next prompts and project-scoped quick prompts. Transcript facts select copy;
//! provider output is never copied into a suggested prompt.

use super::json::{get, s};
use serde_json::Value;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Activity {
    Answer,
    Changes,
    Checked,
    Problem,
    Plan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reply {
    Verify,
    Review,
    Summarize,
    Investigate,
    NextStep,
    Explain,
    EdgeCases,
    StartPlan,
}

impl Reply {
    pub(crate) fn keys(self) -> (&'static str, &'static str) {
        match self {
            Self::Verify => ("quickPrompts.verify.label", "quickPrompts.verify.text"),
            Self::Review => ("quickPrompts.review.label", "quickPrompts.review.text"),
            Self::Summarize => (
                "quickPrompts.summarize.label",
                "quickPrompts.summarize.text",
            ),
            Self::Investigate => (
                "quickPrompts.investigate.label",
                "quickPrompts.investigate.text",
            ),
            Self::NextStep => ("quickPrompts.nextStep.label", "quickPrompts.nextStep.text"),
            Self::Explain => ("quickPrompts.explain.label", "quickPrompts.explain.text"),
            Self::EdgeCases => (
                "quickPrompts.edgeCases.label",
                "quickPrompts.edgeCases.text",
            ),
            Self::StartPlan => (
                "quickPrompts.startPlan.label",
                "quickPrompts.startPlan.text",
            ),
        }
    }
}

impl Activity {
    pub(crate) fn replies(self) -> &'static [Reply] {
        use Reply::*;
        match self {
            Self::Answer => &[Explain, NextStep, Summarize],
            Self::Changes => &[Verify, Review, Summarize],
            Self::Checked => &[Review, EdgeCases, Summarize],
            Self::Problem => &[Investigate, NextStep, Explain],
            Self::Plan => &[StartPlan, Review, Explain],
        }
    }
}

/// Read only the recent, current turn. The newest completed tool is authoritative for
/// failures (a retry may already have recovered an earlier failure).
pub(crate) fn recent_activity(timeline: &[Rc<Value>]) -> Option<Activity> {
    let mut answer = false;
    let mut plan = None;
    let mut changed_since_check = false;
    let mut latest_tool = None;
    let mut latest_check = None;
    for row in timeline.iter().rev().take(64) {
        let item = get(row, "item");
        match s(get(item, "type")) {
            "user_message" => break,
            "error" if latest_tool.is_none() && !answer => return Some(Activity::Problem),
            "assistant_message" => {
                let text = s(&item["text"]).trim();
                if !answer
                    && latest_tool.is_none()
                    && item["daemonOwned"] == true
                    && text.starts_with("[System Error] ")
                {
                    return Some(Activity::Problem);
                }
                answer |= !text.is_empty();
            }
            "todo" => {
                plan.get_or_insert_with(|| {
                    get(item, "items").as_array().is_some_and(|tasks| {
                        tasks.iter().any(|task| {
                            get(task, "completed") != &Value::Bool(true)
                                && s(get(task, "status")) != "completed"
                        })
                    })
                });
            }
            "tool_call" => {
                let detail = get(item, "detail");
                let kind = s(get(detail, "type"));
                let status = s(get(item, "status"));
                if matches!(status, "failed" | "error")
                    || (kind == "shell"
                        && get(detail, "exitCode")
                            .as_i64()
                            .is_some_and(|code| code != 0))
                {
                    latest_tool.get_or_insert(false);
                    if kind == "shell" && verification_command(s(get(detail, "command"))) {
                        latest_check.get_or_insert(false);
                    }
                } else if status == "completed" {
                    latest_tool.get_or_insert(true);
                    if matches!(kind, "edit" | "write" | "patch" | "apply_patch") {
                        changed_since_check |= latest_check.is_none();
                    }
                    if kind == "plan" {
                        plan.get_or_insert(true);
                    }
                    if kind == "shell" && verification_command(s(get(detail, "command"))) {
                        latest_check.get_or_insert(true);
                    }
                }
            }
            _ => {}
        }
    }
    if latest_tool == Some(false) {
        Some(Activity::Problem)
    } else if changed_since_check {
        Some(Activity::Changes)
    } else if latest_check == Some(false) {
        Some(Activity::Problem)
    } else if latest_check == Some(true) {
        Some(Activity::Checked)
    } else if plan == Some(true) {
        Some(Activity::Plan)
    } else if answer || latest_tool == Some(true) {
        Some(Activity::Answer)
    } else {
        None
    }
}

fn verification_command(command: &str) -> bool {
    // Only a test program or runner subcommand counts, never a mention in
    // search results, a path, or the arguments to a different command.
    command.split([';', '&', '|', '\n']).take(32).any(|part| {
        let mut words = part.split_ascii_whitespace().take(32);
        let Some(program) = words.find(|word| !word.contains('=')) else {
            return false;
        };
        let program = program.rsplit('/').next().unwrap_or_default();
        match program {
            "pytest" | "jest" | "vitest" | "ctest" => true,
            "python" | "python3" => words.next() == Some("-m") && words.next() == Some("pytest"),
            "cargo" | "go" | "dotnet" | "make" | "npm" | "pnpm" | "yarn" | "bun" | "npx" | "uv" => {
                let subcommand = words.find(|word| !word.starts_with(['-', '+']) && *word != "run");
                matches!(
                    subcommand,
                    Some(
                        "test"
                            | "tests"
                            | "nextest"
                            | "pytest"
                            | "jest"
                            | "vitest"
                            | "lint"
                            | "clippy"
                            | "check"
                    )
                )
            }
            _ => false,
        }
    })
}

pub(super) fn project_preference(host_id: &str, project_id: &str) -> String {
    // JSON tuple encoding avoids collisions even for path-like project and host ids.
    format!("quickPrompts:{}", serde_json::json!([host_id, project_id]))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct QuickPrompt {
    pub id: String,
    pub label: String,
    pub text: String,
}

pub(super) fn saved_prompts(value: Option<&Value>) -> Vec<QuickPrompt> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| {
            let id = value.get("id")?.as_str()?;
            let label = value.get("label")?.as_str()?;
            let text = value.get("text")?.as_str()?;
            if id.is_empty() || label.trim().is_empty() || text.trim().is_empty() {
                return None;
            }
            Some(QuickPrompt {
                id: id.to_owned(),
                label: label.to_owned(),
                text: text.to_owned(),
            })
        })
        .collect()
}

/// A slash command is the whole outgoing message. Never combine it with another draft or
/// attachments; ordinary prompts are appended without replacing the text or selection.
pub(super) fn quick_prompt_text(
    draft: &str,
    has_attachments: bool,
    prompt: &str,
) -> Option<String> {
    if prompt.trim_start().starts_with('/') {
        if !draft.is_empty() || has_attachments {
            return None;
        }
    } else if draft.trim_start().starts_with('/') {
        return None;
    }
    if draft.is_empty() {
        // The editor would treat a saved `/name` (without arguments) as an active
        // completion and Enter would select a menu item rather than submit the draft.
        let mut text = prompt.to_owned();
        if prompt.starts_with('/') && !prompt.contains(char::is_whitespace) {
            text.push(' ');
        }
        return Some(text);
    }
    let trailing_newlines = draft
        .as_bytes()
        .iter()
        .rev()
        .take_while(|&&c| c == b'\n')
        .count();
    let separator = ["\n\n", "\n", ""][trailing_newlines.min(2)];
    Some(format!("{draft}{separator}{prompt}"))
}

/// Provider commands are inserted with a trailing space so the slash completion is closed
/// and the user can supply arguments. Display hints are not command text.
pub(super) fn command_name(command: &Value) -> Option<&str> {
    let name = s(get(command, "name")).trim().trim_start_matches('/');
    (!name.is_empty()
        && !name.chars().any(|c| c.is_whitespace() || c == '/')
        && !super::autocomplete::CLIENT_SLASH_COMMANDS
            .iter()
            .any(|local| {
                local.name.eq_ignore_ascii_case(name)
                    || local
                        .aliases
                        .iter()
                        .any(|alias| alias.eq_ignore_ascii_case(name))
            }))
    .then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn timeline(items: Vec<Value>) -> Vec<Rc<Value>> {
        items
            .into_iter()
            .map(|item| Rc::new(json!({"item": item})))
            .collect()
    }

    #[test]
    fn recommendations_do_not_reuse_activity_before_a_new_prompt() {
        let rows = timeline(vec![
            json!({"type":"tool_call", "status":"failed"}),
            json!({"type":"assistant_message", "text":"Could not finish"}),
            json!({"type":"user_message", "text":"Unrelated request"}),
            json!({"type":"assistant_message", "text":""}),
        ]);
        assert_eq!(recent_activity(&rows), None);
    }

    #[test]
    fn recommendations_follow_recovered_verification_not_the_initial_failure() {
        let verify = |status, code| {
            json!({"type":"tool_call", "status":status,
            "detail":{"type":"shell","command":"cargo test task", "exitCode":code}})
        };
        let mut rows = timeline(vec![
            json!({"type":"user_message"}),
            json!({"type":"tool_call", "status":"completed", "detail":{"type":"edit"}}),
            verify("failed", 1),
        ]);
        assert_eq!(
            recent_activity(&rows).unwrap().replies()[0],
            Reply::Investigate
        );
        rows.extend(timeline(vec![verify("completed", 0)]));
        assert_eq!(recent_activity(&rows).unwrap().replies()[0], Reply::Review);
    }

    #[test]
    fn recommendations_offer_verification_after_an_edit_made_after_the_checks() {
        let rows = timeline(vec![
            json!({"type":"user_message"}),
            json!({"type":"tool_call", "status":"completed",
                "detail":{"type":"shell", "command":"cargo test targeted", "exitCode":0}}),
            json!({"type":"tool_call", "status":"completed", "detail":{"type":"write"}}),
        ]);
        assert_eq!(recent_activity(&rows).unwrap().replies()[0], Reply::Verify);
    }

    #[test]
    fn system_failures_are_not_mistaken_for_answers_or_quoted_errors() {
        let error = "[System Error] Provider exited mid-message";
        let mut rows = timeline(vec![
            json!({"type":"assistant_message","daemonOwned":true,"text":error}),
        ]);
        assert_eq!(
            recent_activity(&rows).unwrap().replies()[0],
            Reply::Investigate
        );
        rows.extend(timeline(vec![
            json!({"type":"assistant_message","text":error}),
        ]));
        assert_eq!(recent_activity(&rows).unwrap().replies()[0], Reply::Explain);
    }

    #[test]
    fn edits_after_failed_checks_need_a_real_rerun_not_a_mention_of_tests() {
        let command = |text| {
            json!({"type":"tool_call","status":"completed",
            "detail":{"type":"shell","command":text,"exitCode":0}})
        };
        let mut rows = timeline(vec![
            json!({"type":"tool_call","status":"failed",
                "detail":{"type":"shell","command":"cargo test","exitCode":1}}),
            json!({"type":"tool_call","status":"completed","detail":{"type":"patch"}}),
            command("ls tests"),
            command("echo test"),
            command("rg check src"),
        ]);
        assert_eq!(recent_activity(&rows).unwrap().replies()[0], Reply::Verify);
        for rerun in [
            "cd app && npm run test",
            "CI=1 /usr/bin/cargo check",
            "python -m pytest",
        ] {
            rows.push(Rc::new(json!({"item":command(rerun)})));
            assert_eq!(recent_activity(&rows).unwrap().replies()[0], Reply::Review);
            rows.pop();
        }
    }

    #[test]
    fn quick_prompt_preserves_unicode_and_existing_newlines_and_isolates_commands() {
        assert_eq!(
            quick_prompt_text("기존 내용\n", false, "다음 작업").as_deref(),
            Some("기존 내용\n\n다음 작업")
        );
        assert_eq!(
            quick_prompt_text("don't clear this", false, "/compact "),
            None
        );
        assert_eq!(quick_prompt_text("", true, "/compact "), None);
        assert_eq!(quick_prompt_text(" /compact", false, "review"), None);
        assert_eq!(
            quick_prompt_text("", false, "/compact ").as_deref(),
            Some("/compact ")
        );
    }

    #[test]
    fn quick_commands_cannot_shadow_client_actions_or_restart_completion() {
        assert_eq!(command_name(&json!({"name": "clear"})), None);
        assert_eq!(command_name(&json!({"name": "exit"})), None);
        let command = json!({"name": "/compact"});
        let name = command_name(&command).unwrap();
        let text = quick_prompt_text("", false, &format!("/{name}")).unwrap();
        let mut menu = super::super::autocomplete::ComposerAutocomplete::new();
        menu.update(&text, text.len());
        assert!(!menu.visible());
    }

    #[test]
    fn project_preference_is_scoped_by_host_and_project_without_separator_collisions() {
        let a = project_preference("host:one", "project");
        let b = project_preference("host", "one:project");
        let c = project_preference("host:one", "second");
        let preferences = json!({(a.clone()): [{"id":"single", "label":"Review", "text":"Review these changes"}]});
        assert_eq!(
            saved_prompts(preferences.get(&a))[0].text,
            "Review these changes"
        );
        assert!(saved_prompts(preferences.get(&b)).is_empty());
        assert!(saved_prompts(preferences.get(&c)).is_empty());
    }
}
