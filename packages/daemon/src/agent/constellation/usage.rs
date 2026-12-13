//! A trend is a suffix of consecutive *observations*, never a token estimate from text.
use super::super::inspector;
use serde_json::{Value, json};

const USED: &str = "contextWindowUsedTokens";
const LIMIT: &str = "contextWindowMaxTokens";

pub(super) fn view(agent: &Value, now: i64) -> Value {
    let (usage, windows, turns, reset) = inspector::context_readings(agent);
    let mut result = json!({"used":usage[USED],"max":usage[LIMIT]});
    let Some((used, limit)) = usage[USED]
        .as_u64()
        .zip(usage[LIMIT].as_u64())
        .filter(|&(_, m)| m > 0)
    else {
        return result;
    };
    if reset != i64::MIN
        && windows
            .last()
            .and_then(|w| w[0].as_i64())
            .is_none_or(|ms| ms <= reset)
    {
        result["used"] = Value::Null;
        return result;
    }
    let remaining = limit.saturating_sub(used);
    result["remaining"] = json!(remaining);
    let current = turns
        .last()
        .filter(|t| t["id"] == agent["activeTurnId"] && t["endMs"].is_null());
    // OMP polls an active turn. Require two distinct increases in that same
    // turn, a meaningful time span, and a fresh reading before using a clock.
    if let Some(start) = current.and_then(|t| t["startMs"].as_i64())
        && let Some(end) = windows.last().and_then(|w| w[0].as_i64())
        && (0..=60_000).contains(&now.saturating_sub(end))
    {
        let (mut at, mut count, mut changes) = (end, used, 0);
        for (i, row) in windows.iter().rev().enumerate() {
            let Some((ms, n)) = row[0].as_i64().zip(row[1].as_u64()) else {
                break;
            };
            if ms < start
                || ms <= reset
                || row[2] != limit
                || ms > at
                || n > count
                || (i == 0 && n != used)
                || end.saturating_sub(ms) > 300_000
            {
                break;
            }
            changes += usize::from(n < count);
            (at, count) = (ms, n);
        }
        if changes >= 2 && end - at >= 10_000 {
            let rate = (used - count) as f64 * 60_000.0 / (end - at) as f64;
            result["perMinute"] = json!(rate.ceil() as u64);
            result["minutes"] = json!((remaining as f64 / rate).ceil() as u64);
            return result;
        }
    }
    // Don't count partial turns, span a model switch, bridge missing usage,
    // or extrapolate across a shrink (compaction, reset or context eviction).
    let model = agent["runtimeInfo"]["model"]
        .as_str()
        .or_else(|| agent["config"]["model"].as_str());
    let recent = turns.iter().rev().skip(usize::from(current.is_some()));
    let mut latest = None;
    let mut oldest = used;
    let mut intervals = 0;
    for turn in recent.take(7) {
        let sample = &turn["usage"];
        let Some(count) = sample[USED].as_u64() else {
            break;
        };
        if turn["outcome"] != "turn_completed"
            || turn["startMs"].as_i64().is_none_or(|ms| ms <= reset)
            || sample[LIMIT] != limit
            || count > oldest
            || turn["model"].as_str() != model
        {
            break;
        }
        if latest.is_some() {
            intervals += 1;
        } else {
            latest = Some(count);
        }
        oldest = count;
    }
    if let Some(latest) = latest
        && intervals >= 2
        && latest > oldest
        && (current.is_some() || latest == used)
    {
        let rate = (latest - oldest) as f64 / f64::from(intervals);
        result["perTurn"] = json!(rate.ceil() as u64);
        result["turns"] = json!((remaining as f64 / rate).ceil() as u64);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_shrink_or_missing_reading_breaks_the_trend_instead_of_faking_spare_turns() {
        let turns = [300, 500, 600, 800].map(
            |n| json!({"outcome":"turn_completed","startMs":n,"usage":{(USED):n,(LIMIT):1000}}),
        );
        let mut agent =
            json!({"lastUsage":{(USED):800.0,(LIMIT):1000},"inspectorSamples":{"turns":turns}});
        assert_eq!(view(&agent, 1000)["turns"], 2);
        agent["inspectorSamples"]["turns"][1]["usage"][USED] = json!(900);
        assert!(view(&agent, 1000)["turns"].is_null());
        agent["inspectorSamples"]["turns"][1]["usage"][USED] = Value::Null;
        assert!(view(&agent, 1000)["turns"].is_null());
    }
    #[test]
    fn live_rate_expires_and_compaction_invalidates_old_readings() {
        let mut agent = json!({"activeTurnId":"a","lastUsage":{(USED):600,(LIMIT):1000},"inspectorSamples":{
            "turns":[{"id":"a","startMs":100}],"windows":[[100,400,1000],[15100,500,1000],[30100,600,1000]]}});
        assert_eq!(view(&agent, 31000)["minutes"], 1);
        assert!(view(&agent, 100000)["minutes"].is_null());
        agent["inspectorSamples"]["resetMs"] = json!(30101);
        assert!(view(&agent, 31000)["used"].is_null());
    }
}
