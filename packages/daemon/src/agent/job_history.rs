use serde_json::{Value, json};

pub(super) const KEY: &str = "backgroundWorkHistory";
const MAX_RECENT: usize = 24;
// Retain failed work ahead of ordinary history, without an unbounded snapshot.
fn unreviewed(row: &Value) -> bool {
    row["status"] == "failed" && row["reviewed"] != true
}

pub(super) fn acknowledge(snapshot: &mut Value, id: &str) -> anyhow::Result<()> {
    let job = snapshot[KEY]
        .as_array_mut()
        .and_then(|rows| {
            rows.iter_mut()
                .find(|r| r["id"] == id && r["status"] == "failed")
        })
        .ok_or_else(|| anyhow::anyhow!("No failed background job for this session"))?;
    job["reviewed"] = json!(true);
    Ok(())
}

/// Keep only confirmed terminal outcomes. A missing live offer (host restart,
/// handoff or eviction) does not prove that anything finished or was stopped.
pub(super) fn merge(snapshot: &mut Value, incoming: Vec<Value>) -> bool {
    let old = snapshot[KEY].as_array();
    let mut rows = old.cloned().unwrap_or_default();
    for row in incoming {
        let id = row["id"].as_str().filter(|id| !id.is_empty());
        if id.is_none()
            || !matches!(
                row["status"].as_str(),
                Some("completed" | "failed" | "canceled")
            )
            || row.get("token").is_some()
            || !row["finishedAtMs"].is_i64()
        {
            continue;
        }
        if let Some(previous) = rows
            .iter_mut()
            .find(|previous| previous["id"].as_str() == id)
        {
            // A late delivery can add output to an already settled run.
            if let (Some(previous), Value::Object(row)) = (previous.as_object_mut(), row) {
                previous.extend(row);
            }
        } else {
            rows.push(row);
        }
    }
    rows.sort_unstable_by(|a, b| {
        b["finishedAtMs"]
            .as_i64()
            .cmp(&a["finishedAtMs"].as_i64())
            .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
    });
    // A full set of pinned failures must not hide newer output.
    let mut pinned = 0;
    let mut position = 0;
    rows.retain(|row| {
        position += 1;
        if unreviewed(row) {
            pinned += 1;
        }
        position <= MAX_RECENT || (unreviewed(row) && pinned <= MAX_RECENT)
    });
    if old.map(Vec::as_slice).unwrap_or_default() == rows.as_slice() {
        return false;
    }
    snapshot[KEY] = Value::Array(rows);
    true
}

pub(super) fn summary(agent: &Value, live: bool) -> Option<Value> {
    let running = if live {
        agent["liveProviderTasks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["background"] == true)
            .count()
    } else {
        0
    };
    let recent = agent[KEY].as_array().map(Vec::as_slice).unwrap_or_default();
    if running == 0 && recent.is_empty() {
        return None;
    }
    let failed = recent.iter().filter(|row| unreviewed(row)).count();
    Some(json!({"running": running, "failed": failed, "recent": recent.len()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_failure_survives_success_traffic_and_late_output_cannot_undo_review() {
        let mut snapshot = json!({});
        let failure = json!({"id":"old","finishedAtMs":1,"status":"failed"});
        merge(&mut snapshot, vec![failure.clone()]);
        merge(
            &mut snapshot,
            (2..32)
                .map(|n| json!({"id":n.to_string(),"finishedAtMs":n,"status":"completed"}))
                .collect(),
        );
        assert_eq!(snapshot[KEY][0]["id"], "31");
        assert_eq!(snapshot[KEY][MAX_RECENT]["id"], "old");
        assert_eq!(summary(&snapshot, true).unwrap()["failed"], 1);
        assert!(acknowledge(&mut snapshot, "31").is_err());
        acknowledge(&mut snapshot, "old").unwrap();
        merge(&mut snapshot, vec![failure]);
        assert_eq!(
            summary(&snapshot, true).unwrap(),
            json!({"running":0,"failed":0,"recent":24})
        );
    }

    #[test]
    fn background_history_retains_newest_outcomes_and_never_stop_authority() {
        let mut snapshot = json!({});
        let rows = (0..30)
            .map(|i| json!({"id":i.to_string(), "finishedAtMs":i, "status":"failed"}))
            .collect();
        assert!(merge(&mut snapshot, rows));
        assert_eq!(snapshot[KEY].as_array().unwrap().len(), 24);
        assert_eq!(snapshot[KEY][23]["id"], "6");
        assert!(!merge(
            &mut snapshot,
            vec![
                json!({"id":"unconfirmed", "finishedAtMs":31, "status":"running"}),
                json!({"id":"offer", "finishedAtMs":31, "status":"failed", "token":"active"}),
            ]
        ));
        assert!(merge(
            &mut snapshot,
            vec![
                json!({"id":"29", "finishedAtMs":29, "status":"failed", "output":"actual output"})
            ]
        ));
        assert_eq!(snapshot[KEY][0]["output"], "actual output");
        assert_eq!(
            summary(&snapshot, true).unwrap(),
            json!({"running":0,"failed":24,"recent":24})
        );
    }
}
