//! A goal passes on observations, never on an assistant's claim of success.

use std::{
    io::Read,
    path::{Component, Path},
    sync::LazyLock,
};

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{AgentManager, AppState, Run, text};

#[derive(Serialize, Deserialize)]
pub(super) struct Outcome {
    pub(super) turn: String,
    pub(super) model: String,
    pub(super) checks: Vec<bool>,
    pub(super) answer: String,
}

// Keep raw logs, tool arguments and provider errors out of both the checkpoint
// and the comparison. Suppress rather than partially display credential blocks.
fn sensitive(s: &str) -> bool {
    static CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?i)(?:-----BEGIN .*PRIVATE KEY|\b(?:authorization|cookie|password|passwd|api[_-]?key|secret|token|\w+[_-](?:token|key|secret|password))['\"]?\s*[:=]|\bbearer\s+\S+|\b(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|AKIA)[a-z0-9_-]{8,}|://[^/\s]+:[^/\s]+@)"#
    ).expect("credential pattern")
    });
    CREDENTIAL.is_match(s)
}

pub(super) fn safe_debate_text(s: &str) -> bool {
    !s.trim().is_empty()
        && s.trim() != "[redacted]"
        && !sensitive(s)
        && !s.chars().any(|c| {
            (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

pub(in crate::agent) fn excerpt(s: &str) -> String {
    const BYTES: usize = 4096;
    let end = s.floor_char_boundary(BYTES.min(s.len()));
    // A credential prefix may start just before the clipping boundary.
    if sensitive(&s[..s.floor_char_boundary((BYTES + 512).min(s.len()))]) {
        return "[redacted]".into();
    }
    if s.len() > end {
        format!("{}…", &s[..end])
    } else {
        s.to_owned()
    }
}

pub(super) fn validate(criteria: &[String]) -> Result<()> {
    ensure!((1..=6).contains(&criteria.len()), "Enter 1–6 checks");
    for criterion in criteria {
        ensure!(
            criterion.len() <= 320
                && !criterion.trim().is_empty()
                && !sensitive(criterion)
                && !criterion.chars().any(char::is_control),
            "Invalid or sensitive check"
        );
        if let Some((name, needle)) = criterion.split_once(" :: ") {
            ensure!(
                !name.is_empty()
                    && !needle.trim().is_empty()
                    && !name.contains(['\\', ':'])
                    && Path::new(name)
                        .components()
                        .all(|c| matches!(c, Component::Normal(_))),
                "Use a relative file path and a required literal separated by ‘ :: ’"
            );
        } else {
            ensure!(
                !criterion.contains([';', '|', '&', '`', '$', '<', '>', '(', ')'])
                    && criterion.trim() == criterion,
                "Enter one unchained check command per line"
            );
        }
    }
    Ok(())
}

pub(super) fn goal_prompt(run: &Run) -> String {
    let mut prompt = format!(
        "Work toward this goal in the current checkout. Attempt {}/{}. Do not change or bypass the checks. Report remaining gaps, not credentials.\n\n{}\n\nRequired checks (run commands individually exactly as written after editing; file :: text means the file must contain that literal):",
        run.attempts.len() + 1,
        run.plan.limit,
        run.plan.prompt
    );
    let previous = run.attempts.last().and_then(|a| a.outcome.as_ref());
    for (i, criterion) in run.plan.criteria.iter().enumerate() {
        let status = match previous.and_then(|p| p.checks.get(i)) {
            Some(true) => "previously passed; recheck",
            Some(false) => "previously unmet",
            None => "required",
        };
        prompt.push_str(&format!("\n- {criterion} ({status})"));
    }
    prompt
}

fn contains(root: &Path, path: &str, needle: &str) -> Result<bool> {
    const FILE_LIMIT: u64 = 1024 * 1024;
    let root = root.canonicalize()?;
    let file = root.join(path).canonicalize()?;
    ensure!(file.starts_with(&root), "File outside the checkout");
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= FILE_LIMIT,
        "Unsupported check file"
    );
    let mut body = String::new();
    std::fs::File::open(file)?
        .take(FILE_LIMIT + 1)
        .read_to_string(&mut body)?;
    Ok(body.len() as u64 <= FILE_LIMIT && body.contains(needle))
}

fn command_passed(rows: &[Value], turn: &str, command: &str) -> bool {
    rows.iter()
        .rev()
        .find(|r| {
            let item = &r["item"];
            r["turnId"] == turn
                && item["type"] == "tool_call"
                && item["detail"]["type"] == "shell"
                && item["detail"]["command"] == command
        })
        .is_some_and(|r| r["item"]["status"] == "completed" && r["item"]["detail"]["exitCode"] == 0)
}

fn final_answer<'a>(rows: &'a [Value], turn: &str) -> Option<&'a str> {
    for row in rows.iter().rev() {
        let item = &row["item"];
        if item["type"] == "user_message"
            || text(row, "turnId").is_some_and(|id| !id.is_empty() && id != turn)
        {
            break;
        }
        if row["turnId"] == turn
            && item["type"] == "assistant_message"
            && let Some(answer) = text(item, "text").filter(|s| !s.trim_start().is_empty())
        {
            return Some(answer);
        }
    }
    None
}

pub(super) async fn outcome(
    manager: &AgentManager,
    id: &str,
    turn: &str,
    model: &str,
    cwd: &str,
    criteria: &[String],
) -> Result<Outcome> {
    let cwd = cwd.to_owned();
    let turn = turn.to_owned();
    let criteria = criteria.to_vec();
    let model = model.to_owned();
    // Work on a bounded projection off the runtime thread. Each decision agent
    // gets a fresh session; older or untagged turns cannot satisfy a criterion.
    let page = manager.observe_timeline(id, &json!({"limit":128})).await?;
    tokio::task::spawn_blocking(move || {
        let rows = page["rows"].as_array().context("Missing timeline")?;
        let answer = final_answer(rows, &turn);
        ensure!(
            answer.is_some() || !criteria.is_empty(),
            "Missing final answer"
        );
        let checks = criteria
            .iter()
            .map(|criterion| match criterion.split_once(" :: ") {
                Some((name, needle)) => contains(Path::new(&cwd), name, needle).unwrap_or(false),
                None => command_passed(rows, &turn, criterion),
            })
            .collect();
        Ok(Outcome {
            turn,
            model,
            checks,
            answer: excerpt(answer.unwrap_or_default()),
        })
    })
    .await?
}

pub(super) async fn review(
    app: &AppState,
    cwd: &str,
    id: &str,
    turn: &str,
    stop: &CancellationToken,
) -> Result<Value> {
    let diff = app
        .git
        .read_diff(
            Path::new(cwd),
            &json!({"mode":"uncommitted", "detail":"summary"}),
            stop.child_token(),
        )
        .await?;
    ensure!(
        diff["error"].is_null() && diff["diffTooLarge"] != true,
        "Cannot read checkout evidence"
    );
    let files = diff["files"].as_array().context("No checkout evidence")?;
    let paths: Vec<_> = files
        .iter()
        .take(24)
        .filter_map(|f| {
            let path = text(f, "path")?;
            (path.len() <= 240 && !sensitive(path))
                .then_some(json!({"path":path,"untracked":f["untracked"] == true}))
        })
        .collect();
    let page = app
        .agents
        .observe_timeline(id, &json!({"limit":128}))
        .await?;
    let rows = page["rows"]
        .as_array()
        .context("Missing implementation timeline")?;
    let exits: Vec<_> = rows.iter().rev().filter_map(|r| {
        let item = &r["item"];
        let detail = &item["detail"];
        if r["turnId"] != turn || item["type"] != "tool_call" || detail["type"] != "shell" { return None }
        let name = text(detail, "command")?.split_whitespace().next()?;
        let tool = match name {
            "cargo" | "npm" | "pnpm" | "pytest" | "go" | "make" | "git" | "bun" | "gradle" => name,
            _ => "shell",
        };
        Some(json!({"tool":tool, "exitCode":detail["exitCode"].as_i64(), "completed":item["status"] == "completed"}))
    }).take(12).collect();
    ensure!(
        !files.is_empty() || !exits.is_empty(),
        "No implementation evidence available"
    );
    Ok(json!({"changedFiles":files.len(), "sample":paths, "recentShellResults":exits}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omp_request_after_a_steer_cannot_reuse_an_earlier_decision_answer() {
        let answer = json!({"turnId":"t","item":{"type":"assistant_message","text":"answer"}});
        let usage = json!({"turnId":"t","item":{"type":"assistant_message","text":" ","ompRequest":{"totalTokens":12}}});
        let mut rows = [
            answer,
            json!({"turnId":"t","item":{"type":"tool_call"}}),
            usage,
        ];
        assert_eq!(final_answer(&rows, "t"), Some("answer"));
        rows[1] = json!({"turnId":"t","item":{"type":"user_message","text":"try again"}});
        assert_eq!(final_answer(&rows, "t"), None);
        rows[1] =
            json!({"turnId":"other","item":{"type":"reasoning","ompRequest":{"totalTokens":8}}});
        assert_eq!(final_answer(&rows, "t"), None);
    }

    #[test]
    fn goal_needs_the_latest_exact_success_in_the_same_turn() {
        let row = |turn: &str, command: &str, code: Value| {
            json!({"turnId":turn, "item":{
            "type":"tool_call", "status":"completed", "detail":{"type":"shell","command":command,"exitCode":code}}})
        };
        let mut rows = vec![
            row("old", "cargo test", json!(0)),
            row("new", "echo cargo test", json!(0)),
            row("new", "cargo test", Value::Null),
        ];
        assert!(!command_passed(&rows, "new", "cargo test"));
        rows.push(row("new", "cargo test", json!(0)));
        assert!(command_passed(&rows, "new", "cargo test"));
        rows.push(row("new", "cargo test", json!(1)));
        assert!(!command_passed(&rows, "new", "cargo test"));
    }

    #[test]
    fn file_checks_are_literal_and_confined() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("checkout");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("lib.rs"), "fn hello() {}").unwrap();
        std::fs::write(dir.path().join("outside"), "fn hello() {}").unwrap();
        assert!(contains(&root, "lib.rs", "fn hello").unwrap());
        assert!(!contains(&root, "lib.rs", "fn .*").unwrap());
        assert!(contains(&root, "../outside", "hello").is_err());
        assert!(validate(&["../outside :: hello".into()]).is_err());
        assert!(validate(&["cargo test || true".into()]).is_err());
    }

    #[test]
    fn answers_do_not_echo_credential_blocks_or_break_unicode() {
        assert_eq!(excerpt("a\nAPI_KEY=private\nb"), "[redacted]");
        assert_eq!(excerpt("Authorization: Bearer abc"), "[redacted]");
        assert!(excerpt(&"한".repeat(2000)).ends_with('…'));
    }
}
