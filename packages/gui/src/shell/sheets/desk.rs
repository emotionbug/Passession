//! Single entry point for session-bound tools, including the command palette.
use super::{SheetOps, inbox};
use crate::common::{PanelTarget, UiContext, tr};
use crate::shell::{PaseoShell, response_message};
use makepad_widgets::Cx;
use paseo_gui_core::CoreError;
use serde_json::{Value, json};
use std::time::Duration;

pub(crate) const TOOLS: &[(&str, &str)] = &[
    ("overview", "layout-dashboard"),
    ("briefing", "history"),
    ("lineage", "git-branch"),
    ("inspector", "activity"),
    ("profiles", "settings-2"),
    ("routing", "waypoints"),
    ("memory", "brain"),
    ("library", "book-open"),
    ("missions", "columns-3"),
    ("decisions", "bot"),
    ("templates", "layers"),
    ("signals", "bell"),
    ("artifacts", "folder-open"),
    ("attribution", "git-pull-request"),
    ("releases", "rocket"),
];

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
    shell: &mut PaseoShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
    area: &str,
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
        "overview" => super::overview::open,
        "lineage" => super::overview::lineage,
        "briefing" => inbox::briefing::open,
        _ if !host.supports("agentDesk") => {
            ui.toast(tr("desk.update"), true);
            return;
        }
        "inspector" => super::inspector::open,
        "profiles" => super::profiles::open,
        "routing" => super::routing::open,
        "library" => super::library::open,
        "memory" => super::memory::open,
        "missions" => super::missions::open,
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
    if !host.supports("agentDesk") || target.workspace_id.is_empty() || target.cwd.is_empty() {
        ops.toast(tr("desk.update"), true);
        return false;
    }
    let mut message = json!({
        "type":"agent.desk.execute.request", "agentId":target.id,
        "workspaceId":target.workspace_id, "cwd":target.cwd, "area":area
    });
    message["input"] = input;
    let timeout = if area == "releases" { 300 } else { 60 };
    let id = ops.core.request_with_timeout(
        &target.server_id,
        message,
        "agent.desk.execute.response",
        Some(Duration::from_secs(timeout)),
    );
    ops.track(id, tag);
    true
}

pub(super) fn result<'a>(
    ops: &SheetOps,
    target: &PanelTarget,
    response: &'a Result<Value, CoreError>,
) -> Result<&'a Value, String> {
    if let Some(error) = response_message(response) {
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
