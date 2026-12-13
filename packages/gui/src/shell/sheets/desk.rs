//! Single entry point for session-bound tools, including the command palette.
use super::{SheetFlow, SheetOps, action_label, inbox, row_control};
use crate::common::paint::{Font, TextSpec, rect};
use crate::common::{PanelTarget, UiContext, tr, widgets::RowMetrics};
use crate::shell::{
    PsessShell, hosts, response_message,
    ui::{Ui, Variant},
};
use crate::theme::ControlSize;
use makepad_widgets::{Cx, Cx2d, Rect};
use psess_gui_core::{CoreError, CoreState};
use serde_json::{Value, json};
use std::time::Duration;

pub(super) mod binding;

type Tool = (&'static str, &'static str);

pub(super) struct Group {
    pub title: &'static str,
    pub icon: &'static str,
    pub entries: &'static [Tool],
}

pub(super) const GROUPS: &[Group] = &[
    Group {
        title: "desk.environment",
        icon: "settings-2",
        entries: &[
            ("rules", "settings-2"),
            ("profiles", "settings-2"),
            ("routing", "waypoints"),
            ("models", "activity"),
            ("memory", "brain"),
            ("library", "book-open"),
        ],
    },
    Group {
        title: "desk.execution",
        icon: "workflow",
        entries: &[
            ("simulation", "workflow"),
            ("expansion", "folder-open"),
            ("recovery", "history"),
            ("constellation", "git-branch"),
            ("decisions", "bot"),
            ("templates", "layers"),
            ("signals", "bell"),
            ("upkeep", "calendar-clock"),
        ],
    },
    Group {
        title: "desk.verificationGroup",
        icon: "circle-check",
        entries: &[
            ("impact", "search"),
            ("symbols", "git-branch"),
            ("selection", "list-checks"),
            ("checks", "list-checks"),
            ("verification", "circle-check"),
            ("proof", "circle-check"),
            ("regression", "history"),
            ("visual", "image"),
        ],
    },
    Group {
        title: "desk.delivery",
        icon: "package",
        entries: &[
            ("changes", "git-pull-request"),
            ("attribution", "git-branch"),
            ("artifacts", "folder-open"),
            ("releases", "rocket"),
        ],
    },
    Group {
        title: "desk.sessionGroup",
        icon: "activity",
        entries: &[
            ("knowledge", "book-open"),
            ("inspector", "activity"),
            ("field", "layout-dashboard"),
            ("devices", "settings-2"),
        ],
    },
];

const SHORTCUTS: &[Tool] = &[
    ("overview", "layout-dashboard"),
    ("workhome", "layout-dashboard"),
    ("missions", "columns-3"),
    ("briefing", "history"),
    ("lineage", "git-branch"),
    ("review", "circle-check"),
    ("handoff", "arrow-right"),
    ("teams", "users"),
    ("workflows", "calendar-clock"),
    ("extensions", "blocks"),
];

pub(super) fn needs_control(area: &str) -> bool {
    matches!(
        area,
        "workhome"
            | "simulation"
            | "expansion"
            | "recovery"
            | "proof"
            | "symbols"
            | "selection"
            | "regression"
            | "visual"
    )
}

pub(super) fn needs_studio(area: &str) -> bool {
    needs_control(area)
        || matches!(
            area,
            "rules"
                | "models"
                | "constellation"
                | "knowledge"
                | "upkeep"
                | "checks"
                | "verification"
                | "impact"
                | "changes"
                | "field"
                | "devices"
        )
}

pub(crate) fn catalog() -> impl Iterator<Item = Tool> {
    SHORTCUTS
        .iter()
        .chain(GROUPS.iter().flat_map(|g| g.entries))
        .copied()
}

pub(crate) fn label(area: &str) -> String {
    match area {
        "review" => tr("work.review"),
        "handoff" => tr("work.handoff"),
        "teams" => tr("work.teams"),
        "workflows" => tr("workflows.title"),
        "extensions" => tr("extensions.title"),
        _ => tr(&format!("desk.{area}")),
    }
}

pub(super) fn project<'a>(host: hosts::Host<'a>, target: &PanelTarget) -> Option<&'a str> {
    host.workspace(&target.workspace_id)
        .filter(|w| w["archivedAt"].is_null())
        .and_then(|w| w["projectId"].as_str())
        .filter(|id| !id.is_empty())
}

/// The local dashboard, briefing and tree do not require the desk RPC.
pub(crate) fn tools<'a>(
    state: &'a CoreState,
    target: &'a PanelTarget,
) -> impl Iterator<Item = (&'static str, &'static str)> + 'a {
    let host = inbox::live_host(state, &target.server_id);
    let linked = host.and_then(|h| project(h, target)).is_some();
    let desk = host.is_some_and(|h| h.supports("agentDesk"))
        && !target.cwd.is_empty()
        && !target.workspace_id.is_empty();
    catalog().filter(move |&(area, _)| {
        let Some(host) = host else { return false };
        match area {
            "overview" | "briefing" | "lineage" => linked,
            "missions" => linked && desk,
            area if needs_studio(area) => {
                linked
                    && desk
                    && host.supports("agentStudio")
                    && (!needs_control(area) || host.supports("missionControl"))
            }
            "review" => !target.cwd.is_empty(),
            "teams" => host.supports("agentTeams"),
            "handoff" => host.supports("agentStructuredHandoff"),
            "workflows" => host.supports(psess_protocol::workflows::FEATURE),
            "extensions" => host.supports("pluginDeclarativeUi"),
            _ => desk,
        }
    })
}

/// Two related shortcuts share a row only when both labels fit at the current scale.
pub(super) fn pair(
    ui: &mut Ui,
    cx: &mut Cx2d,
    bounds: Rect,
    active: bool,
    actions: [(&str, &str, &str); 2],
) -> f64 {
    let gap = 8.0;
    let size = ControlSize::Sm;
    let widths = actions.map(|(_, icon, label)| ui.button_width(cx, label, Some(icon), size));
    let spare = bounds.size.x - widths[0] - widths[1] - gap;
    if spare < 0.0 {
        let mut row = bounds;
        for (id, icon, label) in actions {
            row.pos.y += action_label(
                ui,
                cx,
                row,
                active.then_some(id),
                label,
                Some(icon),
                false,
                None,
            )
            .size
            .y;
        }
        return row.pos.y - bounds.pos.y;
    }
    let spec = ui.spec(Font::Regular, 14.0, ui.p.foreground);
    let height =
        (ui.painter.line_height(cx, spec) + 12.0).max(if ui.compact { 44.0 } else { 32.0 });
    let mut left = bounds.pos.x;
    for ((id, icon, label), width) in actions.into_iter().zip(widths) {
        let width = width + spare * 0.5;
        ui.button(
            cx,
            rect(left, bounds.pos.y, width, height),
            id,
            label,
            Some(icon),
            Variant::Outline,
            size,
            active,
        );
        left += width + gap;
    }
    height + 4.0
}

/// Uniform two-line rows keep status visible even with a long task or session title.
pub(super) struct ListRows {
    metrics: RowMetrics,
    title: TextSpec,
    detail: TextSpec,
    pub height: f64,
}

impl ListRows {
    pub fn new(ui: &mut Ui, cx: &mut Cx2d) -> Self {
        let title = ui.spec(Font::Medium, 14.0, ui.p.foreground);
        let detail = ui.small_muted();
        let metrics = RowMetrics::measure(ui.painter, cx, title, Some(detail), 3.0);
        Self {
            metrics,
            title,
            detail,
            height: metrics.height(if ui.compact { 52.0 } else { 44.0 }, 6.0, 16.0),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        ui: &mut Ui,
        cx: &mut Cx2d,
        bounds: Rect,
        id: Option<&str>,
        icon: Option<&str>,
        title: &str,
        detail: &str,
    ) {
        let leading = if icon.is_some() { 16.0 } else { 0.0 };
        let slots = self.metrics.layout(bounds, 8.0, leading, 0.0, 8.0);
        row_control(ui, cx, bounds, id, &format!("{title} · {detail}"));
        if let Some(icon) = icon {
            ui.icon(cx, slots.leading, icon, 16.0, ui.p.muted);
        }
        ui.text(cx, slots.title, self.title, title);
        ui.text(cx, slots.subtitle, self.detail, detail);
    }
}

/// Cross-links push at most one peer. The reverse link pops it, just like Back,
/// restoring the parent's scroll and snapshot rather than stacking another copy.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Origin {
    Direct,
    Tools,
    Peer,
}

impl Origin {
    pub fn peer(self, ops: &mut SheetOps, target: &PanelTarget, area: &'static str) -> SheetFlow {
        if self == Self::Peer {
            return SheetFlow::Close;
        }
        let target = target.clone();
        ops.run(move |shell, cx, ui| open_from(shell, cx, ui, target, area, Self::Peer));
        SheetFlow::Stay
    }
}

pub(super) fn location(ui: &UiContext, target: &PanelTarget) -> String {
    let label = crate::common::host_record(&ui.state, &target.server_id)
        .map(crate::common::host_display_name)
        .unwrap_or(&target.server_id);
    format!("{label} · {}", target.cwd)
}

pub(super) fn launch(ops: &mut SheetOps, target: PanelTarget, area: &'static str) {
    ops.run(move |shell, cx, ui| open(shell, cx, ui, target, area));
}

pub(crate) fn open(
    shell: &mut PsessShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
    area: &str,
) {
    open_from(shell, cx, ui, target, area, Origin::Direct);
}

pub(super) fn open_from(
    shell: &mut PsessShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
    area: &str,
    origin: Origin,
) {
    let Some((host, _)) = inbox::session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let open = match area {
        "teams" => super::teams::open,
        "handoff" => super::handoff::open,
        "review" => super::review_center::open,
        "workflows" => super::workflows::open,
        "extensions" => super::extensions::open,
        "overview" => return super::overview::open(shell, cx, ui, target, origin),
        "lineage" => super::overview::lineage,
        "briefing" => inbox::briefing::open,
        _ if !host.supports("agentDesk")
            || (needs_control(area) && !host.supports("missionControl"))
            || (needs_studio(area)
                && (!host.supports("agentStudio") || project(host, &target).is_none()))
            || target.workspace_id.is_empty()
            || target.cwd.is_empty() =>
        {
            ui.toast(tr("desk.update"), true);
            return;
        }
        "inspector" => super::inspector::open,
        "workhome" => super::workhome::open,
        "simulation" => super::simulation::open,
        "expansion" => super::expansion::open,
        "recovery" => super::recovery::open,
        "proof" => super::proof::open,
        "symbols" => super::symbols::open,
        "selection" => super::selection::open,
        "regression" => super::regression::open,
        "visual" => super::visual::open,
        "rules" => super::rules::open,
        "models" => super::models::open,
        "constellation" => super::constellation::open,
        "knowledge" => super::knowledge::open,
        "upkeep" => super::upkeep::open,
        "checks" => super::checks::open,
        "verification" => super::verification::open,
        "impact" => super::impact::open,
        "changes" => super::changes::open,
        "field" => super::field::open,
        "devices" => super::devices::open,
        "profiles" => super::profiles::open,
        "routing" => super::routing::open,
        "library" => super::library::open,
        "memory" => super::memory::open,
        "missions" => return super::missions::open(shell, cx, ui, target, origin),
        "decisions" => super::decisions::open,
        "releases" => super::releases::open,
        "signals" => super::signals::open,
        "attribution" => super::attribution::open,
        "artifacts" => super::artifacts::open,
        "templates" => super::templates::open,
        _ => return,
    };
    crate::shell::overlays::dismiss_all(shell, cx, ui);
    open(shell, cx, ui, target);
}

pub(super) fn request(
    ops: &mut SheetOps,
    target: &PanelTarget,
    area: &'static str,
    input: Value,
    tag: &str,
) -> bool {
    let Some((host, _)) = inbox::session_owner(&ops.state, target) else {
        ops.toast(tr("work.unavailable"), true);
        return false;
    };
    if !host.supports("agentDesk")
        || (needs_studio(area) && !host.supports("agentStudio"))
        || (needs_control(area) && !host.supports("missionControl"))
        || target.workspace_id.is_empty()
        || target.cwd.is_empty()
    {
        ops.toast(tr("desk.update"), true);
        return false;
    }
    let mut message = json!({
        "type":"agent.desk.execute.request", "agentId":target.id,
        "workspaceId":target.workspace_id, "cwd":target.cwd, "area":area
    });
    message["input"] = input;
    let timeout = match (area, message["input"]["action"].as_str()) {
        ("releases" | "changes", _)
        | ("knowledge", Some("search"))
        | ("missions", Some("plan" | "replan"))
        | ("symbols" | "selection" | "regression", _) => 300,
        _ => 60,
    };
    let id = ops.core.request_with_timeout(
        &target.server_id,
        message,
        "agent.desk.execute.response",
        Some(Duration::from_secs(timeout)),
    );
    ops.track(id, tag);
    true
}

/// Session tools and team requests return a plain error string. Translate only
/// known host responses; preserve provider output, paths and diagnostics verbatim.
pub(super) fn tool_error(response: &Result<Value, CoreError>) -> Option<String> {
    let Ok(payload) = response else {
        return response_message(response);
    };
    let key = match payload["error"].as_str() {
        Some("Session tools require a direct owner connection") => "desk.errors.owner",
        Some("Session tool not permitted" | "Routing requires access to usage reports") => {
            "desk.errors.permission"
        }
        Some("Unknown session tool") => "desk.update",
        Some(
            "Session moved or was archived; reopen session tools"
            | "Session no longer exists"
            | "Session directory no longer exists"
            | "Session project no longer exists"
            | "Session is outside the selected project directory"
            | "Session location changed"
            | "Session or directory changed"
            | "Session project or provider changed. Reopen the profile editor."
            | "Project changed; reopen memory",
        ) => "desk.errors.reopen",
        Some(
            "Profiles changed on the host. Reload before saving."
            | "Routing preferences changed. Reopen routing before saving."
            | "Routing changed. Refresh the team and review the new proposal."
            | "Mission board changed. Refresh before applying changes."
            | "Test selection changed; refresh and review again"
            | "This run changed; refresh before continuing"
            | "The implementation turn changed; refresh before reviewing"
            | "Worker changed; refresh and check the current turn"
            | "Memory changed; reload before editing or forgetting it"
            | "Signal settings changed; reload before saving"
            | "SKILL.md changed; reload it before saving"
            | "Result changed. Refresh the library before using it."
            | "The patch changed. Refresh before marking it reviewed."
            | "Review changed. Refresh first.",
        ) => "desk.errors.conflict",
        Some(
            "Provider catalog unavailable"
            | "Child catalog unavailable"
            | "Selected model is unavailable; refresh the catalog"
            | "The selected model is unavailable. Choose another catalog model."
            | "A selected model is no longer available in this provider",
        ) => "desk.errors.model",
        Some(
            "The selected model's active account is unavailable or out of quota. Check account usage before starting.",
        ) => "desk.errors.quota",
        Some(
            "Release preview expired; preview again"
            | "Release preview already used"
            | "Open a new release preview on this connection"
            | "Release preview superseded; refresh and review again"
            | "Release inputs changed. Refresh and review again."
            | "Checkout changed; refresh release information"
            | "The failed attempt changed; refresh the run before retrying",
        ) => "desk.errors.preview",
        Some("Final verification is running; stop it before starting another task") => {
            "verification.sealed"
        }
        Some("Already submitted recently. Check GitHub before trying again in three minutes.") => {
            "desk.errors.submitted"
        }
        _ => return response_message(response),
    };
    Some(tr(key))
}

pub(super) fn result<'a>(
    ops: &SheetOps,
    target: &PanelTarget,
    response: &'a Result<Value, CoreError>,
) -> Result<&'a Value, String> {
    if let Some(error) = tool_error(response) {
        return Err(error);
    }
    let payload = response.as_ref().map_err(crate::common::error_message)?;
    if payload["agentId"].as_str() != target.id.as_deref()
        || payload["workspaceId"] != target.workspace_id
        || payload["cwd"] != target.cwd
        || payload["success"] != true
        || inbox::session_owner(&ops.state, target).is_none()
    {
        return Err(tr("work.unavailable"));
    }
    Ok(&payload["data"])
}

#[cfg(test)]
mod error_tests {
    use super::*;

    #[test]
    fn stale_approval_needs_review_without_rewriting_external_diagnostics() {
        let rejected = |error: &str| tool_error(&Ok(json!({"success":false, "error":error})));
        assert_eq!(
            rejected("Release preview already used"),
            Some(tr("desk.errors.preview"))
        );
        let diagnostic = "gh: Release preview already used · /work/test";
        assert_eq!(rejected(diagnostic).as_deref(), Some(diagnostic));
        assert_eq!(tool_error(&Ok(json!({"success":true,"error":null}))), None);
    }
}
