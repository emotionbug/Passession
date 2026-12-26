//! Usage report rules from `usage_settings.dart` (original `usage/queries.ts`,
//! `usage/card.tsx`): report ordering, pins, legacy mapping and labels.

use psess_protocol::providers::usage_window_duration_ms;
use serde_json::{Map, Value, json};
use std::borrow::Cow;

use super::time::{is_after, parse_iso, relative};
use crate::features::settings::i18n::{t, ta};
use crate::features::settings::json::{arr, get, obj, str_of};

/// Older daemons put the OMP provider in the account label instead of the heading.
pub(crate) fn report_labels(entry: &Value) -> (Cow<'_, str>, &str) {
    let source = entry["sourceLabel"]
        .as_str()
        .unwrap_or_else(|| str_of(entry, "id"));
    let account = str_of(&entry["account"], "label");
    if entry["sourceId"] == "omp" && source == "OMP" {
        let (legacy_provider, account) = account
            .strip_prefix("OMP · ")
            .and_then(|rest| rest.split_once(" · "))
            .unwrap_or(("", account));
        let provider = entry["analytics"]["provider"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(legacy_provider);
        (
            Cow::Owned(psess_protocol::providers::omp_usage_label(provider)),
            account,
        )
    } else {
        (Cow::Borrowed(source), account)
    }
}

/// Original `supportsUsageReports`.
pub fn supports_usage(server_info: &Value) -> bool {
    let features = obj(server_info, "features");
    features.get("usageSources").and_then(Value::as_bool) == Some(true)
        || features.get("providerUsageList").and_then(Value::as_bool) == Some(true)
}

/// COMPAT(usageAnalytics): pre-analytics hosts only send fetchedAt. On new
/// hosts measurement and request observation are independent timestamps.
fn observed_at(entry: &Value) -> &str {
    entry["observedAt"]
        .as_str()
        .unwrap_or_else(|| str_of(entry, "fetchedAt"))
}

fn later_fetched(shown: &Value, arriving: &Value) -> Value {
    if shown["quotaScope"] == arriving["quotaScope"]
        && is_after(observed_at(shown), observed_at(arriving))
    {
        shown.clone()
    } else {
        arriving.clone()
    }
}

/// Only the owning query can determine membership and session controls. A
/// matching quota from another window can advance a row already on screen.
pub(crate) fn sync_quota(reports: &mut [Value], incoming: &Value) -> bool {
    let Some(scope) = incoming["quotaScope"].as_str().filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(row) = reports
        .iter_mut()
        .find(|row| row["id"] == incoming["id"] && row["quotaScope"] == scope)
    else {
        return false;
    };
    if incoming["report"]["status"] != "available"
        || !is_after(observed_at(incoming), observed_at(row))
    {
        return false;
    }
    let mut next = incoming.clone();
    if let Some(analytics) = next.get_mut("analytics").and_then(Value::as_object_mut) {
        for field in ["active", "switchTargets"] {
            analytics.remove(field);
            if let Some(value) = row["analytics"].get(field) {
                analytics.insert(field.into(), value.clone());
            }
        }
    }
    *row = next;
    true
}

/// Original `upsertReport`.
pub fn upsert(reports: &mut Vec<Value>, report: Value) {
    match reports.iter_mut().find(|r| r.get("id") == report.get("id")) {
        Some(existing) => *existing = later_fetched(existing, &report),
        None => reports.push(report),
    }
}

/// Original `settleReports`: shown reports keep their place, missing ones go,
/// new ones are appended, newer copies stay.
pub fn settle(shown: Option<&[Value]>, finished: Vec<Value>) -> Vec<Value> {
    let mut remaining = finished;
    let mut settled = Vec::new();
    for report in shown.unwrap_or(&[]) {
        if let Some(index) = remaining
            .iter()
            .position(|r| r.get("id") == report.get("id"))
        {
            let arriving = remaining.remove(index);
            settled.push(later_fetched(report, &arriving));
        }
    }
    settled.extend(remaining);
    settled
}

/// Original `replaceReport`: `None` means the host no longer knows the report.
pub fn replace(reports: &mut Vec<Value>, report_id: &str, refreshed: Option<Value>) {
    match refreshed {
        None => reports.retain(|r| str_of(r, "id") != report_id),
        Some(next) => {
            for report in reports.iter_mut() {
                if str_of(report, "id") == report_id {
                    *report = next.clone();
                }
            }
        }
    }
}

/// Original `displayPercent`.
pub fn display_percent(window: &Value, remaining: bool) -> Option<f64> {
    let used = window.get("usedPct").and_then(Value::as_f64);
    let left = window.get("remainingPct").and_then(Value::as_f64);
    let used_pct = used.or(left.map(|l| 100.0 - l));
    if !remaining {
        return used_pct;
    }
    left.or(used_pct.map(|u| 100.0 - u))
}

pub(crate) fn ordered_windows<'a>(entry: &Value, shown: &'a Value) -> Vec<&'a Value> {
    let mut windows = arr(shown, "windows").iter().collect::<Vec<_>>();
    windows.sort_by_key(|window| {
        let id = str_of(window, "id");
        entry["analytics"]["windows"][id]["durationMs"]
            .as_u64()
            .or_else(|| usage_window_duration_ms(id))
            .unwrap_or(u64::MAX)
    });
    windows
}

fn millis(value: &Value) -> Option<i64> {
    parse_iso(value.as_str()?).map(|time| time.timestamp_millis())
}

const MINUTE_MS: i64 = 60_000;
const STALE_MS: i64 = 10 * MINUTE_MS;

pub(crate) fn problem_summary(entry: &Value) -> Option<String> {
    let report = &entry["report"];
    let status = str_of(report, "status");
    if status == "available" {
        return None;
    }
    let problem = &report["problem"];
    let detail = match arr(entry, "loginErrors") {
        errors if errors.len() > 1 => errors
            .iter()
            .map(|error| {
                format!(
                    "{}: {}",
                    str_of(error, "harness"),
                    problem_text(&error["report"])
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => problem_text(report),
    };
    let key = match (status, str_of(problem, "kind")) {
        ("error", _) => "usageAnalytics.fetchFailed",
        ("unavailable", "no_quota") if entry["analytics"]["authFailure"] != true => {
            "usageAnalytics.noQuota"
        }
        ("unavailable", _) => "usageAnalytics.authFailure",
        _ => return None,
    };
    Some(ta(key, &[("detail", &detail)]))
}

pub(crate) fn stale_snapshot(entry: &Value, now_ms: i64) -> bool {
    if entry["report"]["status"] != "available" {
        return entry["lastSuccessful"]["report"]["status"] == "available";
    }
    let Some(at) = millis(&entry["fetchedAt"]) else {
        return false;
    };
    let reset_passed = arr(&entry["report"], "windows").iter().any(|window| {
        millis(&window["resetsAt"]).is_some_and(|reset| at < reset && reset <= now_ms)
    });
    reset_passed || now_ms.saturating_sub(at) > STALE_MS
}

pub(crate) fn window_notice(entry: &Value, window: &Value, stale: bool) -> Option<String> {
    let meta = &entry["analytics"]["windows"][str_of(window, "id")];
    let used = display_percent(window, false);
    let key = if stale {
        None
    } else if meta["retryAfter"] == true {
        (used? >= 100.0).then_some("usageAnalytics.rateLimited")
    } else if meta["status"] == "exhausted" || used.is_some_and(|used| used >= 100.0) {
        Some("usageAnalytics.exhausted")
    } else if meta["status"] == "warning" || used.is_some_and(|used| used >= 80.0) {
        Some("usageAnalytics.nearLimit")
    } else {
        None
    };
    key.map(t)
}

pub(crate) fn reset_label(entry: &Value, window: &Value, stale: bool) -> Option<String> {
    let remaining = relative(window["resetsAt"].as_str(), false)?;
    if remaining.is_empty() {
        return Some(t(if stale {
            "providerUsage.timing.resetTimePassed"
        } else {
            "providerUsage.timing.resettingNow"
        }));
    }
    let meta = &entry["analytics"]["windows"][str_of(window, "id")];
    let key = if meta["rolling"] == true {
        "usageAnalytics.regenerates"
    } else {
        "providerUsage.timing.resetsIn"
    };
    Some(ta(key, &[("duration", &remaining)]))
}

pub(crate) fn next_reset(entry: &Value, now_ms: i64, after_ms: i64) -> Option<i64> {
    if entry["report"]["status"] != "available"
        || entry["sourceId"] != "omp"
        || entry["analytics"]["measuredAtKnown"] != true
    {
        return None;
    }
    let measured = millis(&entry["fetchedAt"])?;
    arr(&entry["report"], "windows")
        .iter()
        .filter_map(|window| {
            let reset = millis(&window["resetsAt"])?;
            let meta = &entry["analytics"]["windows"][str_of(window, "id")];
            (reset > after_ms
                && reset > measured
                && reset > now_ms - 5 * MINUTE_MS
                && meta["rolling"] != true)
                .then_some(reset)
        })
        .min()
}

#[derive(Clone, Copy)]
pub(crate) struct UsagePoint {
    pub at_ms: i64,
    pub used_pct: f64,
    reset_ms: Option<i64>,
}

#[derive(PartialEq, Debug)]
enum Projection {
    DepletesAt(i64),
    AfterReset,
}

pub(crate) fn measured_points(entry: &Value, window: &Value) -> Vec<UsagePoint> {
    let id = str_of(window, "id");
    if entry["analytics"]["windows"][id]["retryAfter"] == true {
        return Vec::new();
    }
    let Some(measured_at) =
        millis(&entry["fetchedAt"]).filter(|_| entry["analytics"]["measuredAtKnown"] == true)
    else {
        return Vec::new();
    };
    let mut points = arr(&entry["analytics"]["history"], id)
        .iter()
        .take(48)
        .filter_map(|point| {
            let at_ms = point["atMs"].as_i64()?;
            let used_pct = point["usedPct"].as_f64()?;
            (at_ms < measured_at && used_pct >= 0.0).then(|| UsagePoint {
                at_ms,
                used_pct,
                reset_ms: point["resetMs"].as_i64(),
            })
        })
        .collect::<Vec<_>>();
    points.sort_by_key(|point| point.at_ms);
    points.dedup_by_key(|point| point.at_ms);
    if let Some(pct) = display_percent(window, false) {
        points.push(UsagePoint {
            at_ms: measured_at,
            used_pct: pct,
            reset_ms: millis(&window["resetsAt"]),
        });
    }
    points
}

fn projection(points: &[UsagePoint], now: i64) -> Option<Projection> {
    let last = points.last()?;
    let reset = last.reset_ms.filter(|reset| *reset > now)?;
    if now < last.at_ms || now.saturating_sub(last.at_ms) > STALE_MS || last.used_pct >= 100.0 {
        return None;
    }
    let mut previous = last;
    let mut count = 1;
    for point in points.iter().rev().skip(1) {
        if point.reset_ms != Some(reset)
            || point.at_ms >= previous.at_ms
            || last.at_ms.saturating_sub(point.at_ms) > 6 * 60 * MINUTE_MS
            || point.used_pct > previous.used_pct
        {
            break;
        }
        count += 1;
        previous = point;
    }
    let elapsed = last.at_ms.saturating_sub(previous.at_ms);
    let delta = last.used_pct - previous.used_pct;
    if count < 3 || elapsed < 10 * MINUTE_MS || delta < 2.0 {
        return None;
    }
    let depletion = last
        .at_ms
        .saturating_add(((100.0 - last.used_pct) * elapsed as f64 / delta).round() as i64);
    if depletion <= now {
        None
    } else if depletion < reset {
        Some(Projection::DepletesAt(depletion))
    } else {
        Some(Projection::AfterReset)
    }
}

pub(crate) fn estimate(
    entry: &Value,
    window: &Value,
    points: &[UsagePoint],
    now: i64,
) -> Option<String> {
    let meta = &entry["analytics"]["windows"][str_of(window, "id")];
    if meta["rolling"] == true || meta["status"] == "exhausted" {
        return None;
    }
    match projection(points, now)? {
        Projection::AfterReset => Some(t("usageAnalytics.likelyLasts")),
        Projection::DepletesAt(ms) => {
            let iso = chrono::DateTime::from_timestamp_millis(ms)?.to_rfc3339();
            let duration = relative(Some(&iso), false)?;
            Some(ta(
                "usageAnalytics.likelyDepletes",
                &[("duration", &duration)],
            ))
        }
    }
}

fn pin(source: &Value, window: &Value) -> Value {
    json!({ "sourceId": source, "windowId": window })
}

/// Original `effectiveUsagePins`.
pub fn effective_pins(preferences: &Value, reports: &[Value]) -> Vec<Value> {
    if let Some(Value::Array(pins)) = preferences.get("pins") {
        return pins.clone();
    }
    let remaining = str_of(preferences, "displayAs") == "remaining";
    let mut pins: Vec<Value> = Vec::new();
    for entry in reports {
        let report = get(entry, "report");
        if str_of(report, "status") != "available" {
            continue;
        }
        let with_percent: Vec<&Value> = ordered_windows(entry, report)
            .into_iter()
            .filter(|w| display_percent(w, remaining).is_some())
            .collect();
        let marked: Vec<&Value> = with_percent
            .iter()
            .copied()
            .filter(|w| w.get("summary").and_then(Value::as_bool) == Some(true))
            .collect();
        let chosen: Vec<&Value> = if marked.is_empty() {
            with_percent.into_iter().take(1).collect()
        } else {
            marked
        };
        for window in chosen {
            let candidate = pin(get(entry, "sourceId"), get(window, "id"));
            if !pins.contains(&candidate) {
                pins.push(candidate);
            }
        }
    }
    pins
}

/// Original `toggleUsagePin`: the first edit snapshots the shown defaults.
pub fn toggle_pin(
    preferences: &Value,
    source_id: &Value,
    window_id: &Value,
    reports: &[Value],
) -> Value {
    let target = pin(source_id, window_id);
    let selected = effective_pins(preferences, reports);
    let next: Vec<Value> = if selected.contains(&target) {
        selected.into_iter().filter(|p| *p != target).collect()
    } else {
        let mut list = selected;
        list.push(target);
        list
    };
    let mut out = preferences.as_object().cloned().unwrap_or_default();
    out.insert("pins".into(), Value::Array(next));
    Value::Object(out)
}

/// COMPAT(providerUsageList): a pre-usageSources host's provider list as
/// report entries (original `listUsageReports`).
pub fn legacy_reports(payload: &Value) -> Vec<Value> {
    arr(payload, "providers")
        .iter()
        .map(|provider| {
            let report = match str_of(provider, "status") {
                "available" => {
                    let mut report = Map::new();
                    report.insert("status".into(), json!("available"));
                    report.insert("windows".into(), Value::Array(arr(provider, "windows").to_vec()));
                    for key in ["balances", "details", "planLabel"] {
                        if let Some(value) = provider.get(key).filter(|v| !v.is_null()) {
                            report.insert(key.into(), value.clone());
                        }
                    }
                    Value::Object(report)
                }
                "error" => json!({"status": "error", "error": str_of(provider, "error")}),
                _ => json!({"status": "unavailable", "problem": {"kind": "no_quota", "detail": str_of(provider, "error")}}),
            };
            json!({
                "id": get(provider, "providerId"),
                "sourceId": get(provider, "providerId"),
                "sourceLabel": get(provider, "displayName"),
                "account": {},
                "fetchedAt": provider.get("fetchedAt").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| get(payload, "fetchedAt").clone()),
                "report": report,
            })
        })
        .collect()
}

/// Original `formatProviderUsageLabel`: the daemon's English labels for the
/// standard windows are translated; any other label shows as sent.
pub fn usage_label(id: &str, label: &str) -> String {
    const REVIEW: &str = "Code review · ";
    if let (Some(rest_id), Some(rest_label)) =
        (id.strip_prefix("code_review:"), label.strip_prefix(REVIEW))
    {
        return format!(
            "{} · {}",
            t("providerUsage.labels.codeReview"),
            usage_label(rest_id, rest_label)
        );
    }
    let standard = match id {
        "session" | "five_hour" => Some(("Session", "session")),
        "weekly" => Some(("Weekly", "weekly")),
        "monthly" => Some(("Monthly", "monthly")),
        "code_review" => Some(("Code review", "codeReview")),
        "credits" => Some(("Credits", "credits")),
        "monthly_credits" => Some(("Monthly credits", "monthlyCredits")),
        _ => None,
    };
    match standard {
        Some((english, key)) if english == label => t(&format!("providerUsage.labels.{key}")),
        _ => label.to_string(),
    }
}

/// Original `usageCopy.problem` / `usageProblemText`.
pub fn problem_text(report: &Value) -> String {
    match str_of(report, "status") {
        "error" => return str_of(report, "error").to_string(),
        "unavailable" => {}
        _ => return String::new(),
    }
    let problem = get(report, "problem");
    if str_of(problem, "kind") == "no_quota" {
        return str_of(problem, "detail").to_string();
    }
    let refreshed_by = str_of(problem, "refreshedBy");
    let remedy = if refreshed_by.is_empty() {
        t("providerUsage.signInAgain")
    } else {
        ta("providerUsage.runToRefresh", &[("command", refreshed_by)])
    };
    if str_of(problem, "kind") == "rejected" {
        let status = crate::features::settings::json::scalar_text(get(problem, "status"));
        return ta(
            "providerUsage.loginRejected",
            &[("status", &status), ("remedy", &remedy)],
        );
    }
    let when = relative(problem.get("expiresAt").and_then(Value::as_str), true).unwrap_or_default();
    ta(
        "providerUsage.loginExpired",
        &[("relativeTime", &when), ("remedy", &remedy)],
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UsageView {
    Unavailable,
    Loading,
    Error,
    Ready,
}

/// Original `resolveUsageView`.
pub fn resolve_view(
    connected: bool,
    supported: bool,
    has_data: bool,
    has_error: bool,
) -> UsageView {
    if !connected || !supported {
        UsageView::Unavailable
    } else if has_data {
        UsageView::Ready
    } else if has_error {
        UsageView::Error
    } else {
        UsageView::Loading
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_analytics_estimates_only_from_rising_same_reset_samples() {
        let p = |minutes: i64, pct, reset: i64| UsagePoint {
            at_ms: minutes * MINUTE_MS,
            used_pct: pct,
            reset_ms: Some(reset * MINUTE_MS),
        };
        let rising = [p(0, 40.0, 150_i64), p(30, 50.0, 150), p(60, 60.0, 150)];
        assert_eq!(
            projection(&rising, 60 * MINUTE_MS),
            Some(Projection::AfterReset)
        );
        let high = [p(0, 60.0, 150), p(30, 70.0, 150), p(60, 80.0, 150)];
        assert_eq!(
            projection(&high, 60 * MINUTE_MS),
            Some(Projection::DepletesAt(120 * MINUTE_MS))
        );
        assert_eq!(projection(&high, 75 * MINUTE_MS), None);
        assert_eq!(
            projection(&[p(0, 60.0, 90), high[1], high[2]], 60 * MINUTE_MS),
            None
        );
        assert_eq!(
            projection(&[high[0], p(30, 90.0, 150), high[2]], 60 * MINUTE_MS),
            None
        );
        assert_eq!(projection(&high[1..], 60 * MINUTE_MS), None);
    }

    #[test]
    fn usage_analytics_resets_once_and_does_not_treat_a_rolling_refill_as_reset() {
        let time = |minutes: i64| {
            chrono::DateTime::from_timestamp_millis(minutes * MINUTE_MS)
                .unwrap()
                .to_rfc3339()
        };
        let entry = json!({"sourceId":"omp","fetchedAt":time(100),
        "analytics":{"measuredAtKnown":true,"windows":{"rolling":{"rolling":true}}},
        "report":{"status":"available","windows":[
            {"id":"obsolete","resetsAt":time(99)},
            {"id":"rolling","resetsAt":time(101)},
            {"id":"five_hour","resetsAt":time(103)},
            {"id":"weekly","resetsAt":time(200)}
        ]}});
        assert_eq!(
            next_reset(&entry, 102 * MINUTE_MS, 0),
            Some(103 * MINUTE_MS)
        );
        assert_eq!(
            next_reset(&entry, 104 * MINUTE_MS, 103 * MINUTE_MS),
            Some(200 * MINUTE_MS)
        );
        assert!(stale_snapshot(&entry, 104 * MINUTE_MS));
        let mut later = entry.clone();
        later["observedAt"] = json!(time(110));
        later["fetchedAt"] = json!(time(90));
        later["analytics"]["active"] = json!(true);
        assert_eq!(later_fetched(&entry, &later)["analytics"]["active"], true);
    }

    #[test]
    fn usage_analytics_orders_explicit_duration_then_standard_then_unknown() {
        let report = json!({"windows":[
            {"id":"unknown"},{"id":"weekly"},{"id":"custom:1d"},{"id":"session"},
            {"id":"opaque:18446744073709551615d"},{"id":"vendor:12h"},{"id":"90m"},
            {"id":"0h"},{"id":"+2h"},{"id":"기간"}
        ]});
        let entry = json!({"analytics":{"windows":{"custom:1d":{"durationMs":3600000}}}});
        let ids = ordered_windows(&entry, &report)
            .into_iter()
            .map(|w| str_of(w, "id"))
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                "custom:1d",
                "90m",
                "session",
                "vendor:12h",
                "weekly",
                "unknown",
                "opaque:18446744073709551615d",
                "0h",
                "+2h",
                "기간"
            ]
        );
    }

    #[test]
    fn settle_keeps_shown_order_drops_missing_and_keeps_newer_copies() {
        let shown = vec![
            json!({"id": "a", "fetchedAt": "2026-01-01T00:00:05Z", "v": 1}),
            json!({"id": "b", "fetchedAt": "2026-01-01T00:00:00Z"}),
        ];
        let finished = vec![
            json!({"id": "c"}),
            json!({"id": "a", "fetchedAt": "2026-01-01T00:00:01Z", "v": 2}),
        ];
        let settled = settle(Some(&shown), finished);
        assert_eq!(
            settled.iter().map(|r| str_of(r, "id")).collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert_eq!(
            settled[0]["v"],
            json!(1),
            "the later-fetched shown copy stays"
        );
    }

    #[test]
    fn default_pins_prefer_summary_windows_and_first_toggle_snapshots_defaults() {
        let reports = vec![json!({
            "sourceId": "claude",
            "report": {"status": "available", "windows": [
                {"id": "session", "usedPct": 10},
                {"id": "weekly", "usedPct": 20, "summary": true}
            ]}
        })];
        let preferences = json!({"displayAs": "used"});
        assert_eq!(
            effective_pins(&preferences, &reports),
            vec![json!({"sourceId": "claude", "windowId": "weekly"})]
        );
        let next = toggle_pin(&preferences, &json!("claude"), &json!("session"), &reports);
        assert_eq!(
            next["pins"],
            json!([{"sourceId": "claude", "windowId": "weekly"}, {"sourceId": "claude", "windowId": "session"}])
        );
        assert_eq!(next["displayAs"], json!("used"));
    }

    #[test]
    fn remaining_display_derives_from_used() {
        assert_eq!(display_percent(&json!({"usedPct": 30.0}), true), Some(70.0));
        assert_eq!(
            display_percent(&json!({"remainingPct": 25.0}), false),
            Some(75.0)
        );
        assert_eq!(display_percent(&json!({}), false), None);
    }
}
