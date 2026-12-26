//! Live provider actions, separate from transcript todos and child sessions.

use super::{
    canvas::{Font, HitTarget, rect_xywh},
    i18n::{t, ta},
    indicator::Indicator,
    json::{get, list, str_of},
    paint::Draw,
};
use makepad_widgets::*;
use serde_json::Value;
use std::collections::HashSet;

pub(super) const HIT_PREFIX: &str = "provider-task-stop:";
pub(super) const INSPECT: &str = "background-inspect:";
pub(super) const COPY: &str = "background-copy:";
pub(super) const CONTEXT: &str = "background-context:";
pub(super) const RERUN: &str = "background-rerun:";
pub(super) const ACK: &str = "background-ack:";
pub(super) const MORE: &str = "background-more";
const RECENT_VISIBLE: usize = 5;

fn show_recent(position: usize, job: &Value, selected: Option<&str>) -> bool {
    position < RECENT_VISIBLE || unreviewed(job) || selected == Some(id(job))
}

pub(super) fn unreviewed(job: &Value) -> bool {
    job["status"] == "failed" && job["reviewed"] != true
}

pub(super) fn id(job: &Value) -> &str {
    job["id"]
        .as_str()
        .or_else(|| job["token"].as_str())
        .unwrap_or("")
}

pub(super) fn rerunnable<'a>(job: &'a Value, cwd: &str) -> Option<&'a str> {
    let command = job["command"].as_str()?;
    (job["kind"] == "shell"
        && id(job).starts_with("omp:")
        && matches!(job["status"].as_str(), Some("completed" | "failed" | "canceled"))
        && !cwd.is_empty()
        && job["rerunCwd"] == cwd
        && !command.is_empty()
        && command.len() <= 240
        && command.trim() == command
        && !command.chars().any(|ch| ch.is_control() || matches!(ch,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')))
        .then_some(command)
}

pub(super) fn output(job: &Value) -> Option<&str> {
    job["output"]
        .as_str()
        .or_else(|| job["resultSummary"].as_str())
        .filter(|s| !s.is_empty())
}

fn kind_label(task: &Value) -> String {
    t(match task["kind"].as_str() {
        Some("shell" | "local_bash") => "claudeTasks.shell",
        Some("extension") => "backgroundWork.extension",
        Some("eval") => "backgroundWork.eval",
        Some("local_agent") => "claudeTasks.subagent",
        Some("local_workflow") => "claudeTasks.workflow",
        Some("monitor_mcp" | "monitor_ws") => "claudeTasks.monitor",
        Some("mcp_task") => "claudeTasks.mcpTask",
        Some("in_process_teammate") => "claudeTasks.teammate",
        _ => "claudeTasks.task",
    })
}

pub(super) fn button(cx: &mut Cx2d, d: &mut Draw, rect: Rect, label: &str, hit: Option<String>) {
    let p = d.look.palette;
    let small = d.look.ui(12.0);
    let hover = hit
        .as_ref()
        .is_some_and(|hit| d.state.hover_hit.as_ref() == Some(hit));
    d.kit
        .rect(cx, rect, if hover { p.surface3 } else { p.surface2 }, 6.0);
    d.kit.label_line(
        cx,
        Font::Regular,
        small,
        1.3,
        if hit.is_some() { p.foreground } else { p.muted },
        dvec2(
            rect.pos.x + 8.0,
            rect.pos.y + (rect.size.y - small * 1.3) * 0.5,
        ),
        label,
        (rect.size.x - 16.0).max(1.0),
    );
    if let Some(hit) = hit {
        d.canvas.add_hit(rect, HitTarget::Chrome(hit));
    }
}

pub(super) fn draw_background(
    cx: &mut Cx2d,
    d: &mut Draw,
    model: &super::tracks::TrackModel,
    rect: Rect,
) -> f64 {
    let p = d.look.palette;
    let small = d.look.ui(12.0);
    let size = d.look.ui(14.0);
    let h = rect.size.y.max((size + small) * 1.3 + 12.0);
    let mut y = rect.pos.y;
    let x = rect.pos.x;
    let w = rect.size.x;
    let mut hidden = 0;
    for (section, rows, limit) in [
        ("jobHistory.running", model.provider_tasks, false),
        ("jobHistory.recent", model.job_history, !model.show_all_jobs),
    ] {
        if !rows.iter().any(is_background) {
            continue;
        }
        d.kit.label_line(
            cx,
            Font::Bold,
            small,
            1.3,
            p.muted,
            dvec2(x + 4.0, y + 6.0),
            &t(section),
            w - 8.0,
        );
        y += small * 1.3 + 12.0;
        for (position, job) in rows.iter().filter(|job| is_background(job)).enumerate() {
            let id = id(job);
            if id.is_empty() {
                continue;
            }
            if limit && !show_recent(position, job, model.selected_job) {
                hidden += 1;
                continue;
            }
            let expanded = model.selected_job == Some(id);
            let token = job["token"].as_str();
            let stop_width = if token.is_some() {
                w.min(d.look.ui(110.0)) * 0.8
            } else {
                0.0
            };
            let row = rect_xywh(x, y, w - stop_width, h);
            let hit = format!("{INSPECT}{id}");
            if expanded || d.state.hover_hit.as_deref() == Some(hit.as_str()) {
                d.kit.rect(cx, row, p.surface2, 6.0);
            }
            let kind = kind_label(job);
            let title = job["description"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&kind);
            d.kit.icon(
                cx,
                if expanded {
                    "chevron-down"
                } else {
                    "chevron-right"
                },
                rect_xywh(x + row.size.x - 24.0, y, 24.0, h),
                14.0,
                p.muted,
            );
            d.kit.label_line(
                cx,
                Font::Regular,
                size,
                1.3,
                p.foreground,
                dvec2(x + 6.0, y + 3.0),
                title,
                (row.size.x - 30.0).max(1.0),
            );
            let line = rect_xywh(
                x + 6.0,
                y + size * 1.3 + 5.0,
                (row.size.x - 12.0).max(1.0),
                small * 1.3,
            );
            if let Some(started_ms) = job["startedAtMs"].as_i64().filter(|_| token.is_some()) {
                d.indicator(
                    cx,
                    Indicator::Elapsed {
                        rect: line,
                        started_ms,
                        size: small,
                        color: p.muted,
                        note: Some((kind, small)),
                    },
                );
            } else {
                let status = match job["status"].as_str() {
                    Some("completed") => t("jobHistory.completed"),
                    Some("failed") if job["reviewed"] == true => {
                        format!("{} · {}", t("jobHistory.failed"), t("jobHistory.reviewed"))
                    }
                    Some("failed") => t("jobHistory.failed"),
                    Some("canceled") => t("jobHistory.canceled"),
                    _ => kind,
                };
                let mut status = status;
                if let Some(code) = job["exitCode"].as_i64() {
                    status.push_str(" · ");
                    status.push_str(&ta("jobHistory.exitCode", &[("code", &code.to_string())]));
                }
                if let Some(end) = job["finishedAtMs"].as_i64() {
                    if let Some(start) = job["startedAtMs"].as_i64().filter(|&start| start <= end) {
                        status.push_str(" · ");
                        status.push_str(&super::format::duration(end.saturating_sub(start)));
                    }
                    status.push_str(" · ");
                    status.push_str(&super::format::message_timestamp(end));
                }
                let color = if unreviewed(job) { p.danger } else { p.muted };
                d.kit.label_line(
                    cx,
                    Font::Regular,
                    small,
                    1.3,
                    color,
                    line.pos,
                    &status,
                    (line.size.x - 18.0).max(1.0),
                );
            }
            d.canvas.add_hit(row, HitTarget::Chrome(hit));
            if let Some(token) = token {
                let pending = model.requested_task_stops.contains(token);
                button(
                    cx,
                    d,
                    rect_xywh(x + w - stop_width + 3.0, y + 2.0, stop_width - 3.0, h - 4.0),
                    &t(if pending {
                        "claudeTasks.stopping"
                    } else {
                        "claudeTasks.stop"
                    }),
                    (!pending).then(|| format!("{HIT_PREFIX}{token}")),
                );
            }
            y += h + 3.0;
            if !expanded {
                continue;
            }
            if let Some(command) = job["command"].as_str().filter(|s| !s.is_empty()) {
                y += d
                    .kit
                    .label(
                        cx,
                        Font::Mono,
                        small,
                        1.4,
                        p.foreground,
                        dvec2(x + 6.0, y + 4.0),
                        command,
                        Some(w - 12.0),
                    )
                    .y
                    + 8.0;
            }
            let has_output = output(job).is_some();
            let label = if job["outputTruncated"] == true {
                "jobHistory.outputTail"
            } else if job["resultSummary"].is_string() && !job["output"].is_string() {
                "jobHistory.result"
            } else if has_output {
                "jobHistory.output"
            } else {
                "jobHistory.noOutput"
            };
            y += d
                .kit
                .label(
                    cx,
                    Font::Regular,
                    small,
                    1.4,
                    p.muted,
                    dvec2(x + 6.0, y + 4.0),
                    &t(label),
                    Some(w - 12.0),
                )
                .y
                + 8.0;
            if let Some(output) = output(job) {
                y += d
                    .kit
                    .label(
                        cx,
                        Font::Mono,
                        small,
                        1.4,
                        p.foreground,
                        dvec2(x + 6.0, y),
                        output,
                        Some(w - 12.0),
                    )
                    .y
                    + 8.0;
            }
            let can_open = job["toolCallId"]
                .as_str()
                .is_some_and(|call| Some(call) == model.selected_job_context)
                || job["rerunCwd"] == model.job_cwd && !model.job_cwd.is_empty();
            let can_run = model.can_rerun_job && rerunnable(job, model.job_cwd).is_some();
            // Full-width controls keep translated labels and touch targets usable
            // on narrow sheets and under large type sizes.
            for (show, key, prefix) in [
                (
                    model.can_acknowledge_job && unreviewed(job),
                    "jobHistory.ack",
                    ACK,
                ),
                (has_output, "jobHistory.copy", COPY),
                (can_open, "jobHistory.context", CONTEXT),
                (can_run, "jobHistory.rerun", RERUN),
            ] {
                if show {
                    button(
                        cx,
                        d,
                        rect_xywh(x + 6.0, y, w - 12.0, h),
                        &t(key),
                        Some(format!("{prefix}{id}")),
                    );
                    y += h + 3.0;
                }
            }
            y += 5.0;
        }
    }
    if hidden > 0 {
        button(
            cx,
            d,
            rect_xywh(x + 6.0, y, w - 12.0, h),
            &ta("jobHistory.more", &[("count", &hidden.to_string())]),
            Some(MORE.into()),
        );
        y += h;
    }
    y - rect.pos.y
}

pub(super) fn offered(agent: &Value) -> &[Value] {
    list(get(agent, "liveProviderTasks"))
}

pub(super) fn is_background(task: &Value) -> bool {
    get(task, "background") == true
}

pub(super) fn has_offer(offers: &[Value], token: &str) -> bool {
    !token.is_empty() && offers.iter().any(|task| get(task, "token") == token)
}

pub(super) fn draw(
    cx: &mut Cx2d,
    d: &mut Draw,
    tasks: &[Value],
    requested: &HashSet<String>,
    rect: Rect,
) -> f64 {
    let p = d.look.palette;
    let size = d.look.ui(14.0);
    let small = d.look.ui(12.0);
    let stop = t("claudeTasks.stop");
    let stopping = t("claudeTasks.stopping");
    let text_width = [stop.as_str(), stopping.as_str()]
        .into_iter()
        .map(|text| d.kit.measure(cx, Font::Regular, small, 1.3, text, None).x)
        .fold(0.0, f64::max);
    let button_width = (text_width + 20.0).max(52.0).min(rect.size.x * 0.5);
    let button_height = rect.size.y.max(if d.look.compact { 44.0 } else { 36.0 });
    let width = (rect.size.x - button_width - 12.0).max(1.0);
    let x = rect.pos.x + 4.0;
    let mut y = rect.pos.y;
    for task in tasks.iter().filter(|task| !is_background(task)) {
        let token = str_of(get(task, "token"));
        if token.is_empty() {
            continue;
        }
        let kind = kind_label(task);
        let description = str_of(get(task, "description")).trim();
        let label = if description.is_empty() {
            kind
        } else {
            format!("{kind}: {description}")
        };
        d.kit.label_line(
            cx,
            Font::Regular,
            size,
            1.3,
            p.foreground,
            dvec2(x, y + (button_height - size * 1.3) * 0.5),
            &label,
            width,
        );
        let row_height = button_height;
        let button = rect_xywh(
            rect.pos.x + rect.size.x - button_width,
            y + (row_height - button_height) * 0.5 + 2.0,
            button_width,
            button_height - 4.0,
        );
        let submitted = requested.contains(token);
        let hit = format!("{HIT_PREFIX}{token}");
        let over = !submitted && d.state.hover_hit.as_deref() == Some(hit.as_str());
        d.kit
            .rect(cx, button, if over { p.surface3 } else { p.surface2 }, 6.0);
        d.kit.label_line(
            cx,
            Font::Regular,
            small,
            1.3,
            if submitted { p.muted } else { p.foreground },
            dvec2(button.pos.x + 10.0, y + (row_height - small * 1.3) * 0.5),
            if submitted { &stopping } else { &stop },
            (button_width - 20.0).max(1.0),
        );
        if !submitted {
            d.canvas.add_hit(button, HitTarget::Chrome(hit));
        }
        y += row_height;
    }
    y - rect.pos.y
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn background_history_rerun_requires_an_exact_shell_and_directory() {
        let mut job = json!({"id":"omp:one","kind":"shell","status":"failed",
            "command":"printf '%s' 'exact  spaces'","rerunCwd":"/work"});
        assert_eq!(rerunnable(&job, "/work"), job["command"].as_str());
        assert_eq!(rerunnable(&job, "/other"), None);
        job["command"] = json!("echo one\n echo two");
        assert_eq!(rerunnable(&job, "/work"), None);
        job["command"] = json!("echo \u{202e}hidden");
        assert_eq!(rerunnable(&job, "/work"), None);
        job["command"] = json!("echo ok");
        job["status"] = json!("running");
        assert_eq!(rerunnable(&job, "/work"), None);
    }

    #[test]
    fn recent_jobs_keep_unreviewed_failures_and_open_output_visible() {
        let mut job = json!({"id":"build","status":"completed"});
        assert!(show_recent(4, &job, None));
        assert!(!show_recent(5, &job, None));
        assert!(show_recent(5, &job, Some("build")));
        job["status"] = json!("failed");
        assert!(show_recent(20, &job, Some("other")));
        job["reviewed"] = json!(true);
        assert!(!show_recent(20, &job, None));
    }

    #[test]
    fn stop_hit_requires_the_current_offer_not_a_task_name() {
        let snapshot = json!({"liveProviderTasks":[{"token":"new","description":"Worker"}]});
        assert!(has_offer(offered(&snapshot), "new"));
        assert!(!has_offer(offered(&snapshot), "old"));
        assert!(!has_offer(offered(&snapshot), "Worker"));
        assert!(!has_offer(offered(&json!({})), "new"));
    }
}
