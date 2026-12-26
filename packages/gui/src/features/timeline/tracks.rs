//! Port of `chrome/composer_tracks.dart` + `stream_chrome.dart` subagent rows:
//! the floating track bar over the stream bottom (background work, tasks and subagents)
//! and its panels (popover above the pill on wide layouts, bottom sheet on
//! compact), with subagent open / archive / detach / delete-finished actions.

use super::canvas::*;
use super::i18n::{t, ta};
use super::json::*;
use super::paint::{Draw, Look};
use super::task_controls;
use crate::common::paint::Painter;
use crate::common::provider_icon::ProviderIcon;
use crate::common::widgets::{
    RowMetrics, STATUS_BUCKET_ORDER, StatusBucket, derive_status_bucket, paint_static_status_badge,
    status_dot_color,
};
use makepad_widgets::*;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;

const PILL_MIN_HEIGHT: f64 = 32.0;
pub(super) const SUBAGENT_BATCH: usize = 20;

pub fn pill_height(cx: &mut Cx, kit: &mut ChatKit, look: Look) -> f64 {
    // Include fallback-font metrics, not just the Latin font's authored line box.
    let regular = kit
        .measure(cx, Font::Regular, look.ui(12.0), 1.3, "Ag한글", None)
        .y;
    let mono = kit
        .measure(cx, Font::Mono, look.ui(12.0), 1.3, "Ag한글", None)
        .y;
    PILL_MIN_HEIGHT.max(regular.max(mono).ceil() + 16.0)
}

pub fn pill_clearance(compact: bool) -> f64 {
    if compact { 8.0 } else { 10.0 }
}

/// Space after the newest row, including the scaled track bar.
pub fn tail_clearance(compact: bool, height: f64) -> f64 {
    (if compact { 24.0 } else { 20.0 }) + height + pill_clearance(compact)
}

/// Distance from the stream bottom to the jump button's bottom edge.
pub fn control_clearance(compact: bool, height: f64) -> f64 {
    pill_clearance(compact) * 2.0 + height
}

/// subagents/select.ts SubagentRow.
#[derive(Clone, Debug)]
pub struct SubagentRow {
    pub psess: bool,
    pub id: String,
    pub server_id: String,
    pub provider: String,
    pub omp_address: Option<String>,
    pub status: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub subtitle: Option<String>,
    pub turn_open: bool,
    pub created_ms: i64,
    pub workspace_id: Option<String>,
    pub cwd: Option<String>,
    pub parent_agent_id: Option<String>,
    pub directory_row: Option<Arc<Value>>,
}

/// track-presentation.ts resolveRowLabel.
pub fn row_label(title: Option<&str>) -> Option<String> {
    let normalized = title.unwrap_or("").trim();
    if normalized.is_empty() || normalized.eq_ignore_ascii_case("new agent") {
        return None;
    }
    Some(normalized.to_owned())
}

impl SubagentRow {
    pub fn key(&self) -> String {
        if self.psess {
            format!("psess:{}:{}", self.server_id, self.id)
        } else {
            format!("provider:{}", self.id)
        }
    }

    /// archive-finished.ts isFinishedSubagent.
    pub fn is_finished(&self) -> bool {
        let s = self.status.as_deref();
        if self.psess {
            matches!(s, Some("idle" | "error"))
        } else {
            matches!(s, Some("completed" | "failed" | "canceled"))
        }
    }

    fn presentation_status(&self) -> Option<&str> {
        if self.psess {
            if self.turn_open {
                return Some("running");
            }
            return if self.status.as_deref() == Some("running") {
                Some("idle")
            } else {
                self.status.as_deref()
            };
        }
        match self.status.as_deref() {
            Some("running") => Some("running"),
            Some("failed") => Some("error"),
            _ => Some("idle"),
        }
    }

    pub fn bucket(&self) -> StatusBucket {
        derive_status_bucket(self.presentation_status(), 0, false, None)
    }

    fn subject(&self) -> Option<String> {
        row_label(self.description.as_deref()).or_else(|| row_label(self.title.as_deref()))
    }

    pub fn label(&self) -> Option<String> {
        match (&self.omp_address, self.subject()) {
            (Some(address), Some(subject)) => Some(format!("{address} · {subject}")),
            (Some(address), None) => Some(address.clone()),
            (None, subject) => subject,
        }
    }

    pub fn row_subtitle(&self) -> Option<String> {
        let described = row_label(self.description.as_deref()).is_some();
        if !self.psess {
            return row_label(self.subtitle.as_deref()).or_else(|| {
                if described {
                    row_label(self.title.as_deref())
                } else {
                    None
                }
            });
        }
        if described {
            row_label(self.title.as_deref())
        } else {
            None
        }
    }
}

/// Progress of "Delete finished subagents" (formerly use-archive-finished
/// ArchiveFinishedStatus).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DeleteFinished {
    #[default]
    Idle,
    Deleting {
        completed: usize,
        total: usize,
    },
    Failed {
        failed: usize,
        total: usize,
    },
}

/// panels/agent-facts-line.ts buildAgentFactsLine: model · thinking · mode ·
/// context usage, each resolved as the composer's controls resolve it, over
/// the panel's providers snapshot.
pub fn facts_line(providers: &[Value], agent: &Value) -> Option<String> {
    use crate::features::composer::controls_model::{
        format_agent_mode_label, format_thinking_option_label, model_label,
    };
    let runtime = get(agent, "runtimeInfo");
    let runtime_model = str_of(get(runtime, "model")).trim();
    let configured = str_of(get(agent, "model")).trim();
    if runtime_model.is_empty() && configured.is_empty() {
        return None;
    }
    let provider = str_of(get(agent, "provider"));
    let model = super::composer_bridge::model_entry(providers, provider, runtime_model)
        .or_else(|| super::composer_bridge::model_entry(providers, provider, configured));
    let mut parts = vec![match model {
        Some(m) => model_label(m),
        None if !runtime_model.is_empty() => runtime_model.to_owned(),
        None => configured.to_owned(),
    }];
    let thinking_id = get(runtime, "thinkingOptionId")
        .as_str()
        .or_else(|| get(agent, "thinkingOptionId").as_str())
        .unwrap_or("");
    let options = model
        .map(|m| list(get(m, "thinkingOptions")))
        .unwrap_or_default();
    let thinking = options
        .iter()
        .find(|o| get(o, "id") == thinking_id)
        .or_else(|| {
            if thinking_id.is_empty() {
                options.iter().find(|o| is_true(get(o, "isDefault")))
            } else {
                None
            }
        });
    match thinking {
        Some(option) => parts.push(format_thinking_option_label(
            option,
            &t("agentControls.thinking.extraHigh"),
        )),
        None if !thinking_id.is_empty() => parts.push(thinking_id.to_owned()),
        None => {}
    }
    let modes = list(get(agent, "availableModes"));
    if let Some(mode) = modes
        .iter()
        .find(|m| get(m, "id") == get(agent, "currentModeId"))
        .or(modes.first())
    {
        parts.push(format_agent_mode_label(mode));
    }
    let usage = get(agent, "lastUsage");
    if let (Some(used), Some(max)) = (
        get(usage, "contextWindowUsedTokens").as_f64(),
        get(usage, "contextWindowMaxTokens").as_f64(),
    ) && used >= 0.0
        && max > 0.0
    {
        let tokens = |v: f64| {
            if v >= 1_000_000.0 {
                format!("{}m", (v / 1_000_000.0).round())
            } else if v >= 1000.0 {
                format!("{}k", (v / 1000.0).round())
            } else {
                format!("{}", v.round())
            }
        };
        let pct = (used / max * 100.0).clamp(0.0, 100.0).round();
        parts.push(format!(
            "{} / {} tokens ({pct}%)",
            tokens(used),
            tokens(max)
        ));
    }
    Some(parts.join(" · "))
}

/// Which track panel is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackPanel {
    Background,
    Tasks,
    Subagents,
}

pub(super) const TRACKS_PANELS: [TrackPanel; 3] = [
    TrackPanel::Background,
    TrackPanel::Tasks,
    TrackPanel::Subagents,
];

pub struct TrackModel<'a> {
    pub tasks: &'a [Value],
    pub provider_tasks: &'a [Value],
    pub job_history: &'a [Value],
    pub show_all_jobs: bool,
    pub selected_job: Option<&'a str>,
    pub can_rerun_job: bool,
    pub can_acknowledge_job: bool,
    pub job_cwd: &'a str,
    pub selected_job_context: Option<&'a str>,
    pub requested_task_stops: &'a HashSet<String>,
    pub rows: &'a [SubagentRow],
    pub subagent_limit: usize,
    pub delete: DeleteFinished,
    pub can_delete_finished: bool,
    pub can_detach: bool,
    pub host_id: &'a str,
    pub providers: &'a [Value],
    pub host_label: &'a dyn Fn(&str) -> String,
}

pub fn visible(model: &TrackModel) -> bool {
    !model.rows.is_empty()
        || !model.tasks.is_empty()
        || !model.provider_tasks.is_empty()
        || !model.job_history.is_empty()
        || model.delete != DeleteFinished::Idle
}

/// track-presentation.ts buildSubagentPillPresentation.
fn subagent_segments(rows: &[SubagentRow]) -> Vec<(Option<StatusBucket>, String)> {
    let mut counts = [0usize; STATUS_BUCKET_ORDER.len()];
    for row in rows {
        let bucket = row.bucket();
        if let Some(index) = STATUS_BUCKET_ORDER.iter().position(|b| *b == bucket) {
            counts[index] += 1;
        }
    }
    let mut segments = Vec::new();
    for (bucket, count) in STATUS_BUCKET_ORDER.into_iter().zip(counts) {
        if bucket == StatusBucket::Done {
            continue;
        }
        if count == 0 {
            continue;
        }
        let c = count.to_string();
        let text = match bucket {
            StatusBucket::Running => ta("subagents.pillLabelWorking", &[("count", &c)]),
            StatusBucket::Failed => ta("subagents.pillLabelFailed", &[("count", &c)]),
            StatusBucket::NeedsInput => {
                if count == 1 {
                    t("subagents.pillLabelNeedsInputOne")
                } else {
                    ta("subagents.pillLabelNeedsInputMany", &[("count", &c)])
                }
            }
            _ => ta("subagents.pillLabelReadyToReview", &[("count", &c)]),
        };
        segments.push((Some(bucket), text));
    }
    if segments.is_empty() {
        let label = if rows.len() == 1 {
            t("subagents.pillLabelOne")
        } else {
            ta(
                "subagents.pillLabelMany",
                &[("count", &rows.len().to_string())],
            )
        };
        segments.push((None, label));
    }
    segments
}

#[allow(clippy::too_many_arguments)]
fn pill(
    cx: &mut Cx2d,
    d: &mut Draw,
    x: f64,
    y: f64,
    height: f64,
    max_w: f64,
    segments: &[(Option<StatusBucket>, String)],
    open: bool,
    id: &str,
    anchor: &mut Area,
) -> f64 {
    let p = d.look.palette;
    let size = d.look.ui(12.0);
    let mut widths = Vec::new();
    let mut total = 24.0;
    for (i, (bucket, text)) in segments.iter().enumerate() {
        let w = d.kit.measure(cx, Font::Regular, size, 1.3, text, None).x
            + if bucket.is_some() { 14.0 } else { 0.0 };
        widths.push(w);
        total += w + if i > 0 { 16.0 } else { 0.0 };
    }
    let w = total.min(max_w);
    let hovered = d.state.hover_hit.as_deref() == Some(id);
    let r = rect_xywh(x, y, w, height);
    let border = if !d.look.compact && cx.has_key_focus(*anchor) {
        p.foreground
    } else {
        p.border_accent
    };
    d.kit.bordered(
        cx,
        r,
        if hovered || open {
            p.surface2
        } else {
            p.surface1
        },
        height * 0.5,
        border,
        1.0,
    );
    cx.begin_turtle(
        Walk {
            abs_pos: Some(r.pos),
            margin: Margin::default(),
            width: Size::Fixed(w),
            height: Size::Fixed(height),
        },
        Layout::default(),
    );
    let mut sx = x + 12.0;
    for ((bucket, text), sw) in segments.iter().zip(&widths) {
        if sx + if bucket.is_some() { 22.0 } else { 8.0 } > x + w - 12.0 {
            break;
        }
        if let Some(bucket) = bucket {
            let center = dvec2(sx + 3.0, y + height * 0.5);
            // A status rollup is not a loading indicator. Do not redraw the
            // retained track layer on every frame while work is running.
            if let Some(color) = status_dot_color(&p, *bucket, true) {
                d.kit.rect(
                    cx,
                    rect_xywh(center.x - 3.0, center.y - 3.0, 6.0, 6.0),
                    color,
                    3.0,
                );
            }
            sx += 14.0;
        }
        let s = d.kit.measure(cx, Font::Regular, size, 1.3, text, None);
        d.kit.label_line(
            cx,
            Font::Regular,
            size,
            1.3,
            if open { p.foreground } else { p.muted },
            dvec2(sx, y + (height - s.y) * 0.5),
            text,
            (x + w - 12.0 - sx).max(8.0),
        );
        sx += sw - if bucket.is_some() { 14.0 } else { 0.0 } + 16.0;
    }
    cx.end_turtle();
    d.canvas.add_hit(r, HitTarget::Chrome(id.to_owned()));
    cx.add_aligned_rect_area(anchor, r);
    w
}

/// The track bar resting `pill_clearance` above `bottom`; records the drawn triggers.
/// Returns the bar's top edge.
#[allow(clippy::too_many_arguments)]
pub fn draw_bar(
    cx: &mut Cx2d,
    d: &mut Draw,
    model: &TrackModel,
    open: Option<TrackPanel>,
    x: f64,
    bottom: f64,
    w: f64,
    height: f64,
    anchors: &mut [Area; TRACKS_PANELS.len()],
) -> f64 {
    let outer = (w - 32.0).min(d.look.typo.content_max_width);
    let bx = x + (w - outer) * 0.5;
    let y = bottom - pill_clearance(d.look.compact) - height;
    let mut cursor = bx;
    let background = model
        .provider_tasks
        .iter()
        .filter(|t| task_controls::is_background(t))
        .count();
    let live = model.provider_tasks.len() - background;
    let has_tasks = !model.tasks.is_empty() || live > 0;
    let has_background = background > 0 || !model.job_history.is_empty();
    let pills = has_background as usize
        + has_tasks as usize
        + (!model.rows.is_empty() || model.delete != DeleteFinished::Idle) as usize;
    if pills > 0 {
        // Rows scrolled under the bar fade into the page above it instead of running into
        // the pills. Only the content column is covered: the prompt rail beside it stays.
        const FADE: f64 = 16.0;
        const STEPS: usize = 8;
        let bg = d.look.palette.surface0;
        let left = (bx - 16.0).max(x);
        let band_w = (outer + 32.0).min(x + w - left);
        let step = FADE / STEPS as f64;
        for i in 0..STEPS {
            let t = (i + 1) as f32 / STEPS as f32;
            d.kit.rect(
                cx,
                rect_xywh(left, y - FADE + step * i as f64, band_w, step),
                with_alpha(bg, bg.w * t * t * 0.9),
                0.0,
            );
        }
        d.kit
            .rect(cx, rect_xywh(left, y, band_w, bottom - y), bg, 0.0);
    }
    let avail = (outer - 4.0 * pills.saturating_sub(1) as f64).max(80.0);
    let mut each = avail / pills.max(1) as f64;
    if has_background {
        // Use the room left by short progress labels before abbreviating the
        // only label that distinguishes background jobs from running agents.
        let others = (pills - 1) as f64;
        let room = avail - others * each.min(d.look.ui(92.0));
        let count = background.to_string();
        let full = if background == 0 {
            t("backgroundWork.title")
        } else if background == 1 {
            t("backgroundWork.one")
        } else {
            ta("backgroundWork.many", &[("count", &count)])
        };
        let size = d.look.ui(12.0);
        let status = if model.job_history.iter().any(task_controls::unreviewed) {
            Some(StatusBucket::Failed)
        } else if background > 0 {
            Some(StatusBucket::Running)
        } else {
            None
        };
        let segment = if d.kit.measure(cx, Font::Regular, size, 1.3, &full, None).x + 38.0 <= room {
            (status, full)
        } else if background == 0 {
            (None, t("jobHistory.short"))
        } else {
            (None, ta("backgroundWork.short", &[("count", &count)]))
        };
        let pw = pill(
            cx,
            d,
            cursor,
            y,
            height,
            room,
            &[segment],
            open == Some(TrackPanel::Background),
            "track:background",
            &mut anchors[TrackPanel::Background as usize],
        );
        cursor += pw + 4.0;
        if others > 0.0 {
            each = (avail - pw) / others;
        }
    } else {
        anchors[TrackPanel::Background as usize] = Area::Empty;
    }
    if has_tasks {
        let label = if live == 0 {
            let completed = model
                .tasks
                .iter()
                .filter(|task| {
                    is_true(get(task, "completed")) || get(task, "status") == "completed"
                })
                .count();
            ta(
                "message.todo.tasksProgress",
                &[
                    ("completed", &completed.to_string()),
                    ("total", &model.tasks.len().to_string()),
                ],
            )
        } else if live == 1 {
            t("claudeTasks.activeOne")
        } else {
            ta("claudeTasks.activeCount", &[("count", &live.to_string())])
        };
        let pw = pill(
            cx,
            d,
            cursor,
            y,
            height,
            each,
            &[(None, label)],
            open == Some(TrackPanel::Tasks),
            "track:tasks",
            &mut anchors[TrackPanel::Tasks as usize],
        );
        cursor += pw + 4.0;
    } else {
        anchors[TrackPanel::Tasks as usize] = Area::Empty;
    }
    if !model.rows.is_empty() || model.delete != DeleteFinished::Idle {
        let segments = subagent_segments(model.rows);
        pill(
            cx,
            d,
            cursor,
            y,
            height,
            (bx + outer - cursor).max(each),
            &segments,
            open == Some(TrackPanel::Subagents),
            "track:subagents",
            &mut anchors[TrackPanel::Subagents as usize],
        );
    } else {
        anchors[TrackPanel::Subagents as usize] = Area::Empty;
    }
    y
}

/// Panel rows (ComposerTrackRow): returns the content height.
#[allow(clippy::too_many_arguments)]
fn panel_rows(
    cx: &mut Cx2d,
    d: &mut Draw,
    painter: &mut Painter,
    icon: &mut DrawIcon,
    model: &TrackModel,
    panel: TrackPanel,
    x: f64,
    y: f64,
    w: f64,
) -> f64 {
    let p = d.look.palette;
    let compact = d.look.compact;
    let base = d.look.ui(14.0);
    let small = d.look.ui(12.0);
    let row_h = RowMetrics::new(
        d.kit
            .measure(cx, Font::Regular, base, 1.4, "Ag한글", None)
            .y,
        0.0,
        0.0,
    )
    .height(
        if compact { 40.0 } else { 32.0 },
        if compact { 8.0 } else { 4.0 },
        28.0,
    );
    let mut cy = y;
    match panel {
        TrackPanel::Background => {
            cy += task_controls::draw_background(
                cx,
                d,
                model,
                rect_xywh(x + 8.0, cy, w - 16.0, row_h),
            );
        }
        TrackPanel::Tasks => {
            if !model.provider_tasks.is_empty() {
                cy += task_controls::draw(
                    cx,
                    d,
                    model.provider_tasks,
                    model.requested_task_stops,
                    rect_xywh(x + 8.0, cy, w - 16.0, row_h),
                );
            }
            if cy > y && !model.tasks.is_empty() {
                d.kit.rect(
                    cx,
                    rect_xywh(x + 8.0, cy + 4.0, w - 16.0, 1.0),
                    p.border_accent,
                    0.0,
                );
                cy += 9.0;
            }
            for task in model.tasks {
                let r = rect_xywh(x + 4.0, cy, w - 8.0, row_h);
                // Wrapped tasks grow their row; single-line rows keep the
                // shared row height and vertical centering.
                let text_h = d.measure(|d| {
                    super::rows::task_rows(
                        cx,
                        d,
                        std::slice::from_ref(task),
                        0.0,
                        0.0,
                        r.size.x - 16.0,
                    )
                });
                let pad = ((row_h - base * 1.4) * 0.5).max(0.0);
                let h = row_h.max(text_h + pad * 2.0);
                super::rows::task_rows(
                    cx,
                    d,
                    std::slice::from_ref(task),
                    r.pos.x + 8.0,
                    cy + (h - text_h) * 0.5,
                    r.size.x - 16.0,
                );
                cy += h;
            }
        }
        TrackPanel::Subagents => {
            let finished = model.rows.iter().filter(|r| r.is_finished()).count();
            if model.can_delete_finished && (finished > 0 || model.delete != DeleteFinished::Idle) {
                let deleting = matches!(model.delete, DeleteFinished::Deleting { .. });
                let r = rect_xywh(x + 4.0, cy, w - 8.0, row_h);
                let hovered = !deleting && d.state.hover_hit.as_deref() == Some("delete-finished");
                if hovered {
                    d.kit.rect(cx, r, p.surface2, 6.0);
                }
                d.kit.icon(
                    cx,
                    "trash-2",
                    rect_xywh(r.pos.x + 8.0, cy, 14.0, row_h),
                    14.0,
                    if hovered { p.foreground } else { p.muted },
                );
                let label = t("subagents.deleteFinishedAction");
                let s = d.kit.label_line(
                    cx,
                    Font::Regular,
                    base,
                    1.3,
                    p.foreground,
                    dvec2(r.pos.x + 30.0, cy + (row_h - base * 1.3) * 0.5),
                    &label,
                    (r.size.x - 120.0).max(20.0),
                );
                let trailing = match model.delete {
                    DeleteFinished::Deleting { completed, total } => {
                        Some(format!("{completed}/{total}"))
                    }
                    DeleteFinished::Failed { failed, total } => Some(ta(
                        "subagents.deleteFinishedRetry",
                        &[
                            ("failed", &failed.to_string()),
                            ("total", &total.to_string()),
                        ],
                    )),
                    DeleteFinished::Idle => None,
                };
                if let Some(trailing) = trailing {
                    d.kit.label(
                        cx,
                        Font::Regular,
                        small,
                        1.3,
                        p.muted,
                        dvec2(r.pos.x + 38.0 + s.x, cy + (row_h - small * 1.3) * 0.5),
                        &trailing,
                        None,
                    );
                }
                if !deleting {
                    d.canvas
                        .add_hit(r, HitTarget::Chrome("delete-finished".into()));
                }
                cy += row_h;
                if !model.rows.is_empty() {
                    d.kit
                        .rect(cx, rect_xywh(x, cy + 4.0, w, 1.0), p.border_accent, 0.0);
                    cy += 9.0;
                }
            }
            // The sheet measures and paints independently. Bound both passes,
            // but keep counts and bulk actions based on the entire roster.
            for row in model.rows.iter().take(model.subagent_limit) {
                let key = row.key();
                let open_id = format!("subagent-open:{key}");
                let hovered_row = d
                    .state
                    .hover_hit
                    .as_deref()
                    .is_some_and(|h| h.ends_with(&key));
                let actions_w = if row.psess {
                    if model.can_detach { 64.0 } else { 32.0 }
                } else {
                    0.0
                };
                let measurement = RowMetrics::new(0.0, 0.0, 0.0).layout(
                    rect_xywh(x + 4.0, cy, w - 8.0, row_h),
                    8.0,
                    14.0,
                    actions_w,
                    8.0,
                );
                let text_w = measurement.title.size.x;
                let mut subject = row.subject();
                let title = if let Some(address) = &row.omp_address {
                    d.kit
                        .layout_clamped(cx, Font::Regular, base, 1.4, address, text_w, 2)
                } else {
                    let label = subject.take().unwrap_or_else(|| t("common.states.loading"));
                    d.kit
                        .layout_clamped(cx, Font::Regular, base, 1.4, &label, text_w, 1)
                };
                let facts = if row.psess {
                    [
                        (row.server_id != model.host_id)
                            .then(|| (model.host_label)(&row.server_id)),
                        row.directory_row.as_deref().and_then(|raw| {
                            facts_line(model.providers, crate::common::json::agent_of(raw))
                        }),
                    ]
                } else {
                    [subject, row.row_subtitle()]
                };
                let facts = facts.each_ref().map(|line| {
                    line.as_ref().map(|line| {
                        d.kit
                            .layout_clamped(cx, Font::Regular, small, 1.4, line, text_w, 1)
                    })
                });
                // Fallback fonts can exceed the requested line-height ratio. Use the
                // same layouts for measurement and painting, including the dry pass.
                let metrics = RowMetrics::new(
                    laidout_size(&title).y,
                    facts
                        .iter()
                        .flatten()
                        .map(|line| laidout_size(line).y)
                        .sum(),
                    0.0,
                );
                let h = metrics.height(
                    if compact { 40.0 } else { 32.0 },
                    if compact { 8.0 } else { 4.0 },
                    28.0,
                );
                let r = rect_xywh(x + 4.0, cy, w - 8.0, h);
                let slots = metrics.layout(r, 8.0, 14.0, actions_w, 8.0);
                if hovered_row {
                    d.kit.rect(cx, r, p.surface2, 6.0);
                }
                d.canvas.add_hit(r, HitTarget::Chrome(open_id));
                let icon_rect = rect_xywh(slots.leading.pos.x, cy + (h - 14.0) * 0.5, 14.0, 14.0);
                if !d.dry() {
                    let svg = super::composer_bridge::provider_svg(model.providers, &row.provider);
                    ProviderIcon::paint(
                        painter,
                        icon,
                        cx,
                        icon_rect,
                        &row.provider,
                        svg.as_deref(),
                        p.muted,
                    );
                    paint_static_status_badge(
                        painter,
                        cx,
                        icon_rect,
                        Some(row.bucket()),
                        &p,
                        if hovered_row { p.surface2 } else { p.surface1 },
                    );
                }
                let actions_visible = compact || d.look.mobile || hovered_row;
                let text_x = slots.title.pos.x;
                cx.begin_turtle(
                    Walk {
                        abs_pos: Some(dvec2(text_x, cy)),
                        margin: Margin::default(),
                        width: Size::Fixed(text_w),
                        height: Size::Fixed(h),
                    },
                    Layout::default(),
                );
                d.kit
                    .draw_laidout(cx, Font::Regular, p.foreground, slots.title.pos, &title);
                let mut ty = slots.subtitle.pos.y;
                for line in facts.iter().flatten() {
                    d.kit
                        .draw_laidout(cx, Font::Regular, p.muted, dvec2(text_x, ty), line);
                    ty += laidout_size(line).y;
                }
                cx.end_turtle();
                if row.psess && actions_visible {
                    let mut ax = r.pos.x + r.size.x - 8.0 - 28.0;
                    let archive = rect_xywh(ax, cy + (h - 28.0) * 0.5, 28.0, 28.0);
                    let archive_id = format!("subagent-archive:{key}");
                    let over = d.state.hover_hit.as_deref() == Some(archive_id.as_str());
                    if over {
                        d.kit.rect(cx, archive, p.surface3, 6.0);
                    }
                    d.kit.icon(
                        cx,
                        "archive",
                        archive,
                        16.0,
                        if over { p.foreground } else { p.muted },
                    );
                    d.canvas.add_hit(archive, HitTarget::Chrome(archive_id));
                    if model.can_detach {
                        ax -= 32.0;
                        let detach = rect_xywh(ax, archive.pos.y, 28.0, 28.0);
                        let detach_id = format!("subagent-detach:{key}");
                        let over = d.state.hover_hit.as_deref() == Some(detach_id.as_str());
                        if over {
                            d.kit.rect(cx, detach, p.surface3, 6.0);
                        }
                        d.kit.icon(
                            cx,
                            "unlink",
                            detach,
                            16.0,
                            if over { p.foreground } else { p.muted },
                        );
                        d.canvas.add_hit(detach, HitTarget::Chrome(detach_id));
                    }
                }
                cy += h;
            }
            if let Some(remaining) = model.rows.len().checked_sub(model.subagent_limit)
                && remaining > 0
            {
                task_controls::button(
                    cx,
                    d,
                    rect_xywh(x + 12.0, cy, w - 24.0, row_h),
                    &ta(
                        "subagents.showMore",
                        &[("count", &remaining.min(SUBAGENT_BATCH).to_string())],
                    ),
                    Some("subagents-more".into()),
                );
                cy += row_h;
            }
        }
    }
    cy - y
}

/// Settled placement; the owner composites this card without remeasuring it.
pub struct PanelLayout {
    pub card: Rect,
    pub above: bool,
    head: f64,
    content: f64,
    bottom_inset: f64,
}

#[allow(clippy::too_many_arguments)]
pub fn measure_panel(
    cx: &mut Cx2d,
    d: &mut Draw,
    painter: &mut Painter,
    icon: &mut DrawIcon,
    model: &TrackModel,
    panel: TrackPanel,
    anchor: Option<Rect>,
    area: Rect,
    bottom_inset: f64,
    above: Option<bool>,
) -> Option<PanelLayout> {
    let compact = d.look.compact;
    let max_w = (area.size.x - 16.0).clamp(0.0, 420.0);
    let w = if compact { area.size.x } else { max_w };
    let content = d.measure(|d| panel_rows(cx, d, painter, icon, model, panel, 0.0, 0.0, w));
    if compact {
        let head = 24.0 + 16.0 + d.look.ui(14.0) * 1.3;
        let h = (head + content + 4.0 + bottom_inset).min(area.size.y * 0.8);
        return (h > 0.0 && w > 0.0).then_some(PanelLayout {
            card: rect_xywh(area.pos.x, area.pos.y + area.size.y - h, w, h),
            above: true,
            head,
            content,
            bottom_inset,
        });
    }
    let anchor = anchor?;
    let wanted = (content + 8.0).min(440.0);
    let top_space = (anchor.pos.y - 12.0 - (area.pos.y + 8.0)).max(0.0);
    let bottom_y = anchor.pos.y + anchor.size.y + 12.0;
    let bottom_space = (area.pos.y + area.size.y - 8.0 - bottom_y).max(0.0);
    let above = above
        .filter(|above| {
            if *above {
                top_space > 0.0
            } else {
                bottom_space > 0.0
            }
        })
        .unwrap_or(wanted <= top_space || top_space >= bottom_space);
    let (h, y) = if above {
        let h = wanted.min(top_space);
        (h, anchor.pos.y - 12.0 - h)
    } else {
        (wanted.min(bottom_space), bottom_y)
    };
    let x = anchor.pos.x.clamp(
        area.pos.x + 8.0,
        (area.pos.x + area.size.x - w - 8.0).max(area.pos.x + 8.0),
    );
    (h > 0.0 && w > 0.0).then_some(PanelLayout {
        card: rect_xywh(x, y, w, h),
        above,
        head: 0.0,
        content,
        bottom_inset: 0.0,
    })
}

/// Paints the card in texture-local coordinates, not its moving window rect.
#[allow(clippy::too_many_arguments)]
pub fn draw_panel(
    cx: &mut Cx2d,
    d: &mut Draw,
    painter: &mut Painter,
    icon: &mut DrawIcon,
    model: &TrackModel,
    panel: TrackPanel,
    layout: &PanelLayout,
) {
    let p = d.look.palette;
    if d.look.compact {
        let title = t(match panel {
            TrackPanel::Background => "backgroundWork.title",
            TrackPanel::Tasks => "message.todo.title",
            TrackPanel::Subagents => "subagents.title",
        });
        let w = layout.card.size.x;
        let h = layout.card.size.y;
        let sheet = rect_xywh(0.0, 0.0, w, h + 12.0);
        d.kit.rect_full(
            cx,
            sheet,
            p.surface0,
            vec4(12.0, 12.0, 0.0, 0.0),
            p.border,
            1.0,
        );
        d.canvas
            .add_hit(sheet, HitTarget::Chrome("track-panel".into()));
        d.kit.rect(
            cx,
            rect_xywh(w * 0.5 - 18.0, 10.0, 36.0, 4.0),
            p.surface2,
            2.0,
        );
        d.kit.label_line(
            cx,
            Font::Medium,
            d.look.ui(14.0),
            1.3,
            p.foreground,
            dvec2(12.0, 28.0),
            &title,
            w - 24.0,
        );
        let body = rect_xywh(
            0.0,
            layout.head,
            w,
            (h - layout.head - layout.bottom_inset).max(0.0),
        );
        let key = "track-panel:y".to_owned();
        let max_y = (layout.content + 4.0 - body.size.y).max(0.0);
        d.state.extent_y.insert(key.clone(), max_y);
        let sy = d
            .state
            .scroll_y
            .get(&key)
            .copied()
            .unwrap_or(0.0)
            .clamp(0.0, max_y);
        if max_y > 0.0 {
            d.canvas.add_hit(body, HitTarget::ScrollY(key.clone()));
        }
        cx.begin_turtle(
            Walk {
                abs_pos: Some(body.pos),
                margin: Margin::default(),
                width: Size::Fixed(body.size.x),
                height: Size::Fixed(body.size.y.max(1.0)),
            },
            Layout::default(),
        );
        d.canvas.push_clip(body);
        panel_rows(cx, d, painter, icon, model, panel, 0.0, body.pos.y - sy, w);
        d.canvas.pop_clip();
        cx.end_turtle();
        super::scrollbar::draw(
            cx,
            d,
            body,
            None,
            None,
            Some(super::scrollbar::Axis {
                key: &key,
                offset: sy,
                max: max_y,
            }),
        );
        return;
    }
    let DVec2 { x: w, y: h } = layout.card.size;
    let r = rect_xywh(0.0, 0.0, w, h);
    let shadow = if d.look.dark() {
        rgba(0x33000000)
    } else {
        rgba(0x0a000000)
    };
    d.kit.rect(cx, r.translate(dvec2(0.0, 4.0)), shadow, 8.0);
    d.kit.bordered(cx, r, p.surface1, 8.0, p.border_accent, 1.0);
    let key = "track-panel:y".to_owned();
    let max_y = (layout.content + 8.0 - h).max(0.0);
    d.state.extent_y.insert(key.clone(), max_y);
    let sy = d
        .state
        .scroll_y
        .get(&key)
        .copied()
        .unwrap_or(0.0)
        .clamp(0.0, max_y);
    if max_y > 0.0 {
        d.canvas.add_hit(r, HitTarget::ScrollY(key.clone()));
    }
    cx.begin_turtle(
        Walk {
            abs_pos: Some(r.pos),
            margin: Margin::default(),
            width: Size::Fixed(w),
            height: Size::Fixed(h.max(1.0)),
        },
        Layout::default().with_clip(true, true),
    );
    d.canvas.push_clip(r);
    panel_rows(cx, d, painter, icon, model, panel, 0.0, 4.0 - sy, w);
    d.canvas.pop_clip();
    cx.end_turtle();
    super::scrollbar::draw(
        cx,
        d,
        r,
        None,
        None,
        Some(super::scrollbar::Axis {
            key: &key,
            offset: sy,
            max: max_y,
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::row_label;

    #[test]
    fn subagent_titles_keep_multiline_content_and_reject_empty_placeholders() {
        for title in [None, Some(""), Some(" \r\n\u{2028} "), Some("New Agent")] {
            assert_eq!(row_label(title), None);
        }
        assert_eq!(
            row_label(Some("# Target\npackages/한글")),
            Some("# Target\npackages/한글".to_owned())
        );
        assert_eq!(
            row_label(Some("  긴 Korean / English title  ")),
            Some("긴 Korean / English title".to_owned())
        );
    }
}
