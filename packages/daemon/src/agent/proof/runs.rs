//! A link names a whole run. A successful subset must never hide missing,
//! failed or cancelled invocations elsewhere in the same run.
use super::{required, text};
use crate::agent::{decisions, memory};
use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Run {
    pub id: String,
    pub verification: bool,
    pub passed: bool,
    pub failed: bool,
    pub stale: bool,
    pub stamped: bool,
    status: String,
    started_at: String,
    commands: Vec<Value>,
}

fn display(command: &str, verification: bool) -> String {
    if verification && memory::sensitive(command) {
        return String::new();
    }
    let command = decisions::excerpt(command);
    if command.len() <= 512 {
        command
    } else {
        format!("{}…", &command[..command.floor_char_boundary(512)])
    }
}

fn run(
    source: &Value,
    suite: &Value,
    stamp: Option<&str>,
    verification: bool,
    newer: &mut HashSet<String>,
) -> Result<Run> {
    let id = required(source, "id")?;
    let expected = source["commands"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let actual = suite["results"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let status = required(source, if verification { "phase" } else { "status" })?;
    let mut passed = status == "passed"
        && !expected.is_empty()
        && expected.len() == actual.len()
        && (!verification
            || (source["active"] == false
                && suite["passed"] == true
                && suite["cancelled"] == false));
    let mut failed = matches!(status, "failed" | "error" | "timedOut");
    let witness = text(suite, "proof").filter(|s| !s.is_empty());
    let mut stale = witness.is_some() && witness != stamp;
    let mut commands = Vec::with_capacity(expected.len());
    for (index, name) in expected.iter().enumerate() {
        let command = name.as_str().unwrap_or_default();
        let result = actual
            .get(index)
            .filter(|result| !command.is_empty() && result["command"] == *name);
        let row = result.unwrap_or(&Value::Null);
        passed &= row["status"] == "passed" && row["exitCode"] == 0 && row["partial"] == false;
        failed |= matches!(text(row, "status"), Some("failed" | "error" | "timedOut"))
            || row["exitCode"]
                .as_i64()
                .is_some_and(|code| code != 0 && row["status"] == "passed");
        // Explorer history is newest first. Even a cancelled rerun invalidates
        // the old verdict; the owner must review the later invocation.
        stale |= !verification && !newer.insert(command.to_owned());
        commands.push(
            json!({"command":display(command,verification), "status":row["status"],
            "exitCode":row["exitCode"],"durationMs":row["durationMs"], "partial":row["partial"]}),
        );
    }
    let started_at = if verification {
        source["started"]
            .as_i64()
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_default()
    } else {
        required(source, "startedAt")?.to_owned()
    };
    Ok(Run {
        id: id.into(),
        verification,
        passed,
        failed,
        stale,
        stamped: witness.is_some(),
        status: status.into(),
        started_at,
        commands,
    })
}

pub(super) fn collect(history: &[Value], last: &Value, stamp: Option<&str>) -> Result<Vec<Run>> {
    let mut runs = Vec::new();
    let mut newer = HashSet::new();
    if !last.is_null() {
        let round = last["rounds"]
            .as_array()
            .and_then(|v| v.last())
            .unwrap_or(&Value::Null);
        runs.push(run(last, round, stamp, true, &mut newer)?);
    }
    for entry in history {
        runs.push(run(entry, entry, stamp, false, &mut newer)?);
    }
    Ok(runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({"id":"one","startedAt":"now","status":"passed","proof":"source","commands":["cargo test"],
            "results":[{"command":"cargo test","status":"passed","exitCode":0,"partial":false}]})
    }

    #[test]
    fn missing_failed_or_mismatched_results_are_not_a_pass() {
        for (key, value) in [
            ("exitCode", json!(1)),
            ("command", json!("cargo check")),
            ("partial", json!(true)),
            ("status", json!("empty")),
        ] {
            let mut row = sample();
            row["results"][0][key] = value;
            assert!(!collect(&[row], &Value::Null, Some("source")).unwrap()[0].passed);
        }
        let mut row = sample();
        row["commands"] = json!(["cargo test", "pytest"]);
        assert!(!collect(&[row], &Value::Null, Some("source")).unwrap()[0].passed);
    }

    #[test]
    fn new_attempt_invalidates_an_older_green_run() {
        let mut newer = sample();
        newer["id"] = json!("two");
        newer["status"] = json!("failed");
        let runs = collect(&[newer, sample()], &Value::Null, Some("source")).unwrap();
        assert!(runs[0].failed && !runs[0].passed);
        assert!(runs[1].stale);
    }
}
