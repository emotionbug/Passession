use super::normalize::Row;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const HOUR_MS: i64 = 3_600_000;
const MAX_POINTS: usize = 48;

#[derive(Deserialize)]
pub(super) struct History {
    entries: Vec<Sample>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sample {
    provider: String,
    account_key: String,
    limit_id: String,
    recorded_at: i64,
    used_fraction: Option<f64>,
    resets_at: Option<i64>,
}

impl Sample {
    fn matches(&self, row: &Row) -> bool {
        if self.provider != row.provider {
            return false;
        }
        let Some(identity) = row.identity.as_deref() else {
            return false;
        };
        // OMP history keys describe the probe credential, not the report's
        // display label. Never match a workspace-less history to an org login.
        let mut parts = self.account_key.split('|');
        if parts.next() != Some("oauth") {
            return false;
        }
        let mut email = None;
        let mut account = None;
        let mut project = None;
        let mut org = None;
        for part in parts {
            match part.split_once(':').map(|(key, _)| key) {
                Some("email") if email.is_none() => email = Some(part),
                Some("account") if account.is_none() => account = Some(part),
                Some("project") if project.is_none() => project = Some(part),
                Some("org") if org.is_none() => org = Some(part),
                // Selected-organization and other credential variants can own
                // different meters. Don't guess how to merge them.
                _ => return false,
            }
        }
        if matches!(row.provider.as_str(), "anthropic" | "openai-codex") {
            let base = email.or(account).or(project);
            match (base, org) {
                (Some(base), Some(org)) => format!("{base}|{org}").eq_ignore_ascii_case(identity),
                (None, Some(org)) => org.eq_ignore_ascii_case(identity),
                (Some(base), None) => base.eq_ignore_ascii_case(identity),
                _ => false,
            }
        } else {
            account
                .or(email)
                .or(project)
                .is_some_and(|key| key.eq_ignore_ascii_case(identity))
        }
    }
}

pub(super) fn series(row: &Row, history: &History, now_ms: i64) -> Value {
    let mut accounts = BTreeSet::new();
    let mut windows: BTreeMap<&str, BTreeMap<i64, (f64, Option<i64>)>> = BTreeMap::new();
    let measured_at = row.report["fetchedAt"]
        .as_str()
        .and_then(|date| chrono::DateTime::parse_from_rfc3339(date).ok())
        .map_or(now_ms, |date| date.timestamp_millis());
    let Some(current_windows) = row.report["windows"].as_array() else {
        return Value::Null;
    };
    // Build only series for meters actually present on this row.
    for window in current_windows {
        let Some(id) = window["id"].as_str() else {
            continue;
        };
        if row.report["windowMetadata"][id]["retryAfter"] != true {
            windows.insert(id, BTreeMap::new());
        }
    }
    for sample in history.entries.iter().filter(|sample| sample.matches(row)) {
        let Some(points) = windows.get_mut(sample.limit_id.as_str()) else {
            continue;
        };
        let Some(pct) = sample
            .used_fraction
            .map(|f| f * 100.0)
            .filter(|pct| pct.is_finite() && *pct >= 0.0)
        else {
            continue;
        };
        if sample.recorded_at > measured_at || sample.recorded_at < now_ms - 7 * 24 * HOUR_MS {
            continue;
        }
        accounts.insert(sample.account_key.as_str());
        if accounts.len() > 1 {
            return Value::Null;
        }
        points.insert(sample.recorded_at, (pct, sample.resets_at));
    }
    // Keep the recent actual points (not interpolated zeros or a synthetic baseline).
    Value::Object(
        windows
            .into_iter()
            .filter_map(|(id, points)| {
                let mut samples = points
                    .into_iter()
                    .rev()
                    .take(MAX_POINTS)
                    .map(|(at, (pct, reset))| json!({"atMs":at,"usedPct":pct,"resetMs":reset}))
                    .collect::<Vec<_>>();
                samples.reverse();
                (!samples.is_empty()).then(|| (id.to_owned(), Value::Array(samples)))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omp_history_keeps_orgs_separate_and_rejects_other_credential_variants() {
        let fetched_at = "2026-12-12T01:00:00Z";
        let now = chrono::DateTime::parse_from_rfc3339(fetched_at)
            .unwrap()
            .timestamp_millis();
        let sample = |key: &str, at, used| {
            json!({"provider":"anthropic","accountKey":key,
            "recordedAt":at,"limitId":"weekly","usedFraction":used})
        };
        let history = serde_json::from_value(json!({"entries":[
            sample("oauth|email:dev@example.test|org:two", now, 0.9),
            sample("oauth|email:dev@example.test", now, 0.8),
            sample("oauth|email:dev@example.test|org:one|selected-org:next", now, 0.7),
            sample("oauth|org:one|email:dev@example.test", now - 1, 0.4),
            sample("oauth|org:one|email:dev@example.test", now + 1, 0.5),
        ]}))
        .unwrap();
        let row = Row {
            provider: "anthropic".into(),
            label: String::new(),
            credentials: vec![],
            identity: Some("email:dev@example.test|org:one".into()),
            report: json!({"fetchedAt":fetched_at,"windows":[{"id":"weekly"}]}),
        };
        assert_eq!(
            series(&row, &history, now)["weekly"],
            json!([
                {"atMs": now - 1, "usedPct": 40.0, "resetMs": null}
            ])
        );
    }
}
