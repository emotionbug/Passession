//! Locale-aware formatting for stream metadata (en / ko): message timestamps
//! (message_actions.dart formatMessageTimestamp), turn durations
//! (_ElapsedLabel.formatDuration) and overview group summaries.

use super::i18n::{t, ta};
use super::layout::UsageFacts;
use super::tools::OverviewSummary;
use chrono::{DateTime, Datelike, Local, TimeZone, Timelike};
use std::fmt::Write as _;

fn korean() -> bool {
    crate::common::locale_tag() == "ko"
}

fn time_of_day(local: &DateTime<Local>) -> String {
    let (pm, hour) = local.hour12();
    if korean() {
        format!(
            "{} {}:{:02}",
            if pm { "오후" } else { "오전" },
            hour,
            local.minute()
        )
    } else {
        format!(
            "{}:{:02} {}",
            hour,
            local.minute(),
            if pm { "PM" } else { "AM" }
        )
    }
}

/// Today: the time; the last week: weekday + time; older: date + time.
pub fn message_timestamp(millis: i64) -> String {
    let Some(local) = Local.timestamp_millis_opt(millis).single() else {
        return String::new();
    };
    let time = time_of_day(&local);
    let today = Local::now().date_naive();
    let days = (today - local.date_naive()).num_days();
    if days == 0 {
        return time;
    }
    let ko = korean();
    if days > 0 && days < 7 {
        let weekday = local.weekday().num_days_from_monday() as usize;
        let name = if ko {
            [
                "월요일",
                "화요일",
                "수요일",
                "목요일",
                "금요일",
                "토요일",
                "일요일",
            ][weekday]
        } else {
            [
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
                "Sunday",
            ][weekday]
        };
        return format!("{name} {time}");
    }
    let date = date_label(
        local.year(),
        local.month(),
        local.day(),
        local.weekday().num_days_from_monday() as usize,
        local.year() == Local::now().year(),
        ko,
    );
    if ko {
        format!("{date} {time}")
    } else {
        format!("{date}, {time}")
    }
}

/// The date of an older message: Korean `11월 14일 (금)` (with `2025년` outside the current
/// year), English `Nov 14, 2025`.
fn date_label(
    year: i32,
    month: u32,
    day: u32,
    weekday: usize,
    this_year: bool,
    ko: bool,
) -> String {
    if ko {
        let short = ["월", "화", "수", "목", "금", "토", "일"][weekday % 7];
        let date = format!("{month}월 {day}일 ({short})");
        if this_year {
            date
        } else {
            format!("{year}년 {date}")
        }
    } else {
        let name = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ][(month as usize).saturating_sub(1) % 12];
        format!("{name} {day}, {year}")
    }
}

/// A whole-second duration in the interface language ("2s", "1m 5s"; "2초", "1분 5초").
pub fn duration(millis: i64) -> String {
    let total = (millis.max(0) / 1000) as u64;
    if total < 60 {
        return ta(
            "common.duration.seconds",
            &[("seconds", &total.to_string())],
        );
    }
    let minutes = total / 60;
    if minutes < 60 {
        let seconds = total % 60;
        let minutes = minutes.to_string();
        return if seconds == 0 {
            ta("common.duration.minutes", &[("minutes", &minutes)])
        } else {
            ta(
                "common.duration.minutesSeconds",
                &[("minutes", &minutes), ("seconds", &seconds.to_string())],
            )
        };
    }
    let hours = (minutes / 60).to_string();
    let rest = minutes % 60;
    if rest == 0 {
        ta("common.duration.hours", &[("hours", &hours)])
    } else {
        ta(
            "common.duration.hoursMinutes",
            &[("hours", &hours), ("minutes", &rest.to_string())],
        )
    }
}

// OMP reports fractional milliseconds from a monotonic clock. Discard the
// floating-point noise of subtracting timestamps, not the raw request facts.
fn request_millis(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}

/// The summary may be ellipsized. The expanded text always repeats the exact
/// counts and cost so narrow screens never lose a fact.
pub(super) fn request_summary(facts: &UsageFacts) -> String {
    let mut title = if let Some(count) = facts.request_count {
        ta(
            "message.requestUsage.turn",
            &[("count", &count.to_string())],
        )
    } else {
        t("message.requestUsage.title")
    };
    if let Some(total) = facts.total {
        title.push_str(" · ");
        title.push_str(&ta(
            "message.requestUsage.tokens",
            &[("count", &total.to_string())],
        ));
    }
    if let Some(cost) = facts.cost {
        write!(title, " · ${cost}").unwrap();
    }
    if let Some(ms) = facts.duration_ms.map(request_millis) {
        write!(title, " · {ms} ms").unwrap();
    }
    title
}

/// Emit only reported metrics. A missing value is distinct from a measured zero.
pub(super) fn request_details(
    facts: &UsageFacts,
    mut add: impl FnMut(&'static str, std::fmt::Arguments<'_>),
) {
    if let Some(count) = facts.request_count {
        add("message.requestUsage.requests", format_args!("{count}"));
    }
    if let Some(total) = facts.total {
        add("message.requestUsage.total", format_args!("{total}"));
    }
    if let Some(cost) = facts.cost {
        add("agentPanel.usage.cost", format_args!("${cost}"));
    }
    for (count, label) in [
        (facts.input, "agentPanel.usage.inputTokens"),
        (facts.output, "agentPanel.usage.outputTokens"),
        (facts.cache_read, "agentPanel.usage.cachedInput"),
        (facts.cache_write, "message.requestUsage.cacheWrite"),
    ] {
        if let Some(count) = count {
            add(label, format_args!("{count}"));
        }
    }
    if let Some(ratio) = facts.cache_hit {
        add(
            "message.requestUsage.cacheHit",
            format_args!("{:.2}%", ratio * 100.0),
        );
    }
    if let Some(rate) = facts.rate {
        add(
            "message.requestUsage.rate",
            format_args!("{rate:.1} {}", t("message.requestUsage.rateUnit")),
        );
    }
    for (duration, label) in [
        (facts.duration_ms, "message.requestUsage.duration"),
        (facts.ttft_ms, "message.requestUsage.ttft"),
    ] {
        if let Some(ms) = duration.map(request_millis) {
            add(label, format_args!("{ms} ms"));
        }
    }
}

/// _OverviewGroup.summaryLabel ("Edited 2 files and ran 3 commands").
pub fn overview_summary(summary: &OverviewSummary) -> String {
    let mut parts = Vec::new();
    for (count, key) in [
        (summary.edited_file_count, "toolCallGroup.editedFiles"),
        (summary.command_count, "toolCallGroup.commands"),
        (summary.read_file_count, "toolCallGroup.readFiles"),
        (summary.search_count, "toolCallGroup.searches"),
        (summary.wait_count, "toolCallGroup.waits"),
        (summary.other_tool_count, "toolCallGroup.otherTools"),
        (summary.psess_call_count, "toolCallGroup.psessCalls"),
    ] {
        if count > 0 {
            let suffix = if count == 1 { "one" } else { "other" };
            parts.push(ta(
                &format!("{key}.{suffix}"),
                &[("count", &count.to_string())],
            ));
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    // A language without a list conjunction (Korean) joins every part with commas.
    let and = t("toolCallGroup.and");
    let joined = match parts.len() {
        1 => parts[0].clone(),
        _ if and.is_empty() => parts.join(", "),
        2 => format!("{} {and} {}", parts[0], parts[1]),
        n => format!("{}, {and} {}", parts[..n - 1].join(", "), parts[n - 1]),
    };
    let mut chars = joined.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// message-compaction-label.ts getCompactionMarkerLabel.
pub fn compaction_label(status: &str, trigger: Option<&str>, pre_tokens: Option<f64>) -> String {
    match status {
        "loading" => return t("message.compaction.loading"),
        "failed" => return t("message.compaction.failed"),
        "skipped" => return t("message.compaction.skipped"),
        _ => {}
    }
    match trigger {
        Some("auto") => t("message.compaction.auto"),
        Some("manual") => t("message.compaction.manual"),
        Some("handoff") => t("message.compaction.handoff"),
        Some("clear") => t("message.compaction.clear"),
        _ => match pre_tokens {
            Some(tokens) if tokens != 0.0 => ta(
                "message.compaction.withTokens",
                &[("tokens", &((tokens / 1000.0).round() as i64).to_string())],
            ),
            _ => t("message.compaction.completed"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{UsageFacts, date_label};

    #[test]
    fn omp_request_details_retain_small_costs_zero_counts_and_exact_timing() {
        let facts = serde_json::json!({"totalTokens":10201,"inputTokens":0,
            "cacheReadTokens":10000,"cacheWriteTokens":100,"outputTokens":101,
            "totalCostUsd":0.000008,"durationMs":2123,"ttftMs":37.5,
            "cacheHitRatio":0.990099,"tokensPerSecond":47.574});
        let metrics = |facts: &serde_json::Value| {
            let mut result = std::collections::HashMap::new();
            super::request_details(&UsageFacts::request(facts), |label, value| {
                result.insert(label, value.to_string());
            });
            result
        };
        let summary = super::request_summary(&UsageFacts::request(&facts));
        for value in ["10201", "$0.000008", "2123 ms"] {
            assert!(summary.contains(value));
        }
        let detail = metrics(&facts);
        assert_eq!(detail["message.requestUsage.total"], "10201");
        assert_eq!(detail["agentPanel.usage.cost"], "$0.000008");
        assert_eq!(detail["agentPanel.usage.inputTokens"], "0");
        assert_eq!(detail["agentPanel.usage.outputTokens"], "101");
        assert_eq!(detail["agentPanel.usage.cachedInput"], "10000");
        assert_eq!(detail["message.requestUsage.cacheWrite"], "100");
        assert_eq!(detail["message.requestUsage.cacheHit"], "99.01%");
        assert_eq!(detail["message.requestUsage.duration"], "2123 ms");
        assert_eq!(detail["message.requestUsage.ttft"], "37.5 ms");
        assert!(detail["message.requestUsage.rate"].starts_with("47.6 "));
        let clock = serde_json::json!({"durationMs":24.698243000000048,"ttftMs":23.78516300000001});
        assert!(super::request_summary(&UsageFacts::request(&clock)).ends_with("24.698 ms"));
        let timing = metrics(&clock);
        assert_eq!(timing["message.requestUsage.duration"], "24.698 ms");
        assert_eq!(timing["message.requestUsage.ttft"], "23.785 ms");
        let partial = metrics(&serde_json::json!({"totalCostUsd":0}));
        assert_eq!(partial["agentPanel.usage.cost"], "$0");
        assert_eq!(partial.len(), 1);
    }

    #[test]
    fn older_dates_follow_the_locale() {
        // 2026-11-14 is a Saturday (index 5 from Monday).
        assert_eq!(date_label(2026, 11, 14, 5, true, true), "11월 14일 (토)");
        assert_eq!(
            date_label(2025, 11, 14, 4, false, true),
            "2025년 11월 14일 (금)"
        );
        assert_eq!(date_label(2025, 1, 3, 4, false, false), "Jan 3, 2025");
        assert_eq!(date_label(2026, 12, 31, 3, true, false), "Dec 31, 2026");
    }
}
