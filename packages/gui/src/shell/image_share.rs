//! Mobile share intake. Local drafts need a destination; document uploads
//! additionally require confirmation naming the host and files.

use std::sync::Arc;

use makepad_widgets::*;
use psess_gui_core::{CoreError, CoreHandle, CoreState};
use psess_gui_platform::{ImageShareError, SharedImages};
use serde_json::{Value, json};

use crate::common::paint::{Font, rect};
use crate::common::{PanelTarget, TabPlacement, UiContext, UiEffect, json as j, tr, tr_args};
use crate::features::composer::{
    self, attachments::ImageImportError, blobs::BlobJob, ops as upload, service,
};
use crate::features::workspace::WorkspacePanelWidgetRefExt;
use crate::theme::ControlSize;

use super::commands::{close_page, navigation_agent_target, toast};
use super::sheets::{ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, hint, separator};
use super::ui::{Ui, Variant};
use super::{PsessShell, ShellRegion, hosts, overlays, panels};

pub(super) fn receive(
    shell: &mut PsessShell,
    cx: &mut Cx,
    share: Result<Arc<SharedImages>, ImageShareError>,
) {
    let error = match share {
        Ok(share) => {
            shell.data.pending_image_share = Some(share);
            present_pending(shell, cx);
            return;
        }
        Err(error) => error,
    };
    let key = match error {
        ImageShareError::Invalid => "shareIntake.invalid",
        ImageShareError::Unsupported => "shareIntake.unsupported",
        ImageShareError::Limits => "shareIntake.limits",
        ImageShareError::Unreadable => "shareIntake.unreadable",
        ImageShareError::Busy => "shareIntake.busy",
    };
    toast(shell, cx, tr(key), true);
}

pub(super) fn present_pending(shell: &mut PsessShell, cx: &mut Cx) {
    if shell.data.restored
        && let Some(share) = shell.data.pending_image_share.take()
    {
        shell.data.overlays.open_sheet(Box::new(ShareSheet {
            share,
            rows: Vec::new(),
            search: Field::new("", &tr("shareIntake.search")),
            confirming: None,
            import: None,
            upload: None,
            poll_reply: false,
        }));
        shell.invalidate_region(cx, ShellRegion::Overlays);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Destination {
    Conversation {
        host: String,
        agent: String,
        workspace: String,
        cwd: String,
        created_at: String,
    },
    NewSession {
        host: String,
    },
}

impl Destination {
    fn target(&self, state: &CoreState) -> Option<PanelTarget> {
        // host() also accepts connection aliases. Never follow one after a
        // host is removed, merged or remapped during review.
        let (Self::Conversation { host, .. } | Self::NewSession { host }) = self;
        let owner = hosts::host(state, host).filter(|owner| owner.server_id() == host.as_str())?;
        match self {
            Self::Conversation {
                host,
                agent,
                workspace,
                cwd,
                created_at,
            } => {
                let session = owner.agent(agent)?;
                (eligible_session(session)
                    && j::text(session, "workspaceId") == workspace.as_str()
                    && j::text(session, "cwd") == cwd.as_str()
                    && j::text(session, "createdAt") == created_at.as_str())
                .then(|| navigation_agent_target(host, session, None))
            }
            Self::NewSession { host } => {
                Some(PanelTarget::new("new_tab", host, "", "").with_data(json!({
                    "creationDraft": {"launch": "chat"}
                })))
            }
        }
    }
}

fn eligible_session(agent: &Value) -> bool {
    !j::text(agent, "id").is_empty()
        && agent["internal"] != true
        && !hosts::is_archived(agent)
        && hosts::parent_agent_id(agent).is_empty()
}

struct Row {
    key: String,
    destination: Destination,
    title: String,
    detail: String,
}

type ImportReply = ToUIReceiver<Vec<Result<Value, ImageImportError>>>;

struct ShareSheet {
    share: Arc<SharedImages>,
    rows: Vec<Row>,
    search: Field,
    confirming: Option<Destination>,
    import: Option<(Destination, ImportReply)>,
    upload: Option<Upload>,
    poll_reply: bool,
}

struct Upload {
    core: CoreHandle,
    id: String,
    destination: Destination,
    images: Vec<Value>,
}

impl Drop for ShareSheet {
    fn drop(&mut self) {
        if let Some(upload) = &self.upload {
            upload.core.cancel_request(&upload.id);
        }
    }
}

fn preview(text: &str) -> String {
    match text.char_indices().nth(320) {
        Some((index, _)) => format!("{}…", &text[..index]),
        None => text.to_owned(),
    }
}

impl ShareSheet {
    fn busy(&self) -> bool {
        self.import.is_some() || self.upload.is_some()
    }

    fn cancel(&mut self, ops: &mut SheetOps) {
        // Closing layers can outlive the tap during their exit animation.
        // Cancel now, not when the layer is finally dropped.
        if let Some(upload) = self.upload.take() {
            upload.core.cancel_request(&upload.id);
            ops.run(move |shell, _, _| {
                shell.data.pending.remove(&upload.id);
            });
        }
    }

    fn start(&mut self, destination: Destination, ops: &mut SheetOps) -> SheetFlow {
        if self.share.files().is_empty() {
            return self.attach(destination, Vec::new(), ops);
        }
        let reply = ImportReply::default();
        let submitted = service::with(|svc| {
            svc.blobs.submit(BlobJob::ImportSharedImages {
                share: self.share.clone(),
                inline: matches!(destination, Destination::NewSession { .. }),
                reply: reply.sender(),
            })
        });
        if !submitted {
            ops.toast(tr("shareIntake.unreadable"), true);
            return SheetFlow::Stay;
        }
        self.import = Some((destination, reply));
        SheetFlow::Stay
    }

    fn attach(
        &mut self,
        destination: Destination,
        images: Vec<Value>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if self.share.documents().is_empty() {
            return self.finish(destination, images, Vec::new(), ops);
        }
        let Some(target) = destination.target(&ops.state) else {
            ops.toast(tr("shareIntake.destinationUnavailable"), true);
            return SheetFlow::Stay;
        };
        if !hosts::host(&ops.state, &target.server_id).is_some_and(|host| host.connected()) {
            ops.toast(tr("shareIntake.connect"), true);
            return SheetFlow::Stay;
        }
        let share = self.share.clone();
        let id = ops
            .core
            .operation(&target.server_id, move |client| async move {
                let files = share
                    .documents()
                    .iter()
                    .cloned()
                    .map(upload::UploadFile::from)
                    .collect();
                upload::upload_files(client, files).await
            });
        ops.track(id.clone(), "share-upload");
        self.upload = Some(Upload {
            core: ops.core.clone(),
            id,
            destination,
            images,
        });
        SheetFlow::Stay
    }

    fn finish(
        &self,
        destination: Destination,
        images: Vec<Value>,
        attachments: Vec<Value>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if images.is_empty() && attachments.is_empty() && self.share.text().is_empty() {
            return SheetFlow::Stay;
        }
        let share = self.share.clone();
        ops.run(move |shell, cx, ui| {
            add_to_draft(
                shell,
                cx,
                ui,
                destination,
                share.text(),
                images,
                attachments,
            );
        });
        SheetFlow::Close
    }
}

impl Sheet for ShareSheet {
    fn title(&self) -> String {
        tr("shareIntake.title")
    }

    fn sync(&mut self, _shell: &PsessShell, state: &CoreState) {
        self.rows.clear();
        if self.busy() {
            return;
        }
        let all_hosts = hosts::hosts(state);
        let new_session = tr("sessionNavigation.newSession");
        let offline = tr("shareIntake.offline");
        for host in &all_hosts {
            let id = host.server_id();
            if id.is_empty() {
                continue;
            }
            let label = host.display_label();
            let mut label = if label.is_empty() {
                id.to_owned()
            } else {
                label
            };
            if all_hosts.iter().any(|other| {
                other.server_id() != id && crate::common::host_display_name(other.0) == label
            }) {
                label = format!("{label} ({id})");
            }
            if !host.connected() {
                label.push_str(" · ");
                label.push_str(&offline);
            }
            self.rows.push(Row {
                key: format!("share:new:{id}"),
                destination: Destination::NewSession { host: id.into() },
                title: new_session.clone(),
                detail: label.clone(),
            });
            for agent in host.agents().filter(|agent| eligible_session(agent)) {
                let agent_id = j::text(agent, "id");
                let cwd = j::text(agent, "cwd");
                let created = j::text(agent, "createdAt");
                self.rows.push(Row {
                    // Use a length-delimited host/session pair, not the visual position;
                    // refreshes may reorder rows during a gesture.
                    key: format!(
                        "share:agent:{}:{id}:{}:{agent_id}:{}:{created}:{}:{cwd}:{}",
                        id.len(),
                        agent_id.len(),
                        created.len(),
                        cwd.len(),
                        j::text(agent, "workspaceId")
                    ),
                    destination: Destination::Conversation {
                        host: id.into(),
                        agent: agent_id.into(),
                        workspace: j::text(agent, "workspaceId").into(),
                        cwd: cwd.into(),
                        created_at: created.into(),
                    },
                    title: agent
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|title| !title.trim().is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| tr("sessionNavigation.untitled")),
                    detail: if cwd.is_empty() {
                        label.clone()
                    } else {
                        format!("{label} · {cwd}")
                    },
                });
            }
        }
    }

    fn draw(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        scope: &mut Scope,
        x: f64,
        y: f64,
        w: f64,
        interactive: bool,
    ) -> f64 {
        let message = if self.busy() {
            tr("shareIntake.adding")
        } else if self.rows.is_empty() {
            tr("shareIntake.noDestination")
        } else {
            tr("shareIntake.choose")
        };
        let mut top = y + hint(ui, cx, x, y, w, &message, false);
        if self.busy() {
            return top - y;
        }
        if !self.share.text().is_empty() {
            top += hint(ui, cx, x, top, w, &preview(self.share.text()), false);
        }
        for file in self.share.files().iter().chain(self.share.documents()) {
            let label = format!("{} · {} KiB", file.name, file.size.div_ceil(1024));
            top += hint(ui, cx, x, top, w, &label, false);
        }
        top += separator(ui, cx, x, top, w);
        let title = ui.spec(Font::Regular, 14.0, ui.p.foreground);
        let detail = ui.spec(Font::Regular, 12.0, ui.p.muted);
        let title_height = ui.painter.line_height(cx, title);
        let detail_height = ui.painter.line_height(cx, detail);
        let row_height = 22.0 + title_height + detail_height;
        let mut query = String::new();
        if self.rows.len() > 8 {
            let height = (title_height + 20.0).max(44.0);
            self.search.draw(cx, scope, rect(x, top, w, height));
            query = self.search.text().trim().to_lowercase();
            top += height + 8.0;
        }
        let mut matched = false;
        for row in &self.rows {
            if !query.is_empty()
                && !row.title.to_lowercase().contains(&query)
                && !row.detail.to_lowercase().contains(&query)
            {
                continue;
            }
            matched = true;
            let bounds = rect(x, top, w, row_height);
            if ui.is_hover(&row.key) || ui.is_pressed(&row.key) {
                ui.fill(cx, bounds, ui.p.surface1, 8.0);
            }
            ui.text(
                cx,
                rect(x + 8.0, top + 10.0, w - 16.0, title_height),
                title,
                &row.title,
            );
            ui.text(
                cx,
                rect(x + 8.0, top + 10.0 + title_height, w - 16.0, detail_height),
                detail,
                &row.detail,
            );
            if interactive {
                ui.control(
                    cx,
                    bounds,
                    &row.key,
                    &format!("{}, {}", row.title, row.detail),
                    AccessibilityRole::ListItem,
                    AccessibilityState::default(),
                );
            }
            top += row_height;
        }
        if !matched && !query.is_empty() {
            top += hint(ui, cx, x, top, w, &tr("shareIntake.noMatch"), false);
        }
        top - y
    }

    fn footer_height(&self) -> f64 {
        44.0
    }

    fn draw_footer(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        x: f64,
        y: f64,
        w: f64,
        interactive: bool,
    ) {
        ui.button(
            cx,
            rect(x, y, w, 44.0),
            "share:cancel",
            &tr("common.actions.cancel"),
            None,
            Variant::Secondary,
            ControlSize::Sm,
            interactive,
        );
    }

    fn click(&mut self, _cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if id == "share:cancel" {
            self.cancel(ops);
            return SheetFlow::Close;
        }
        if self.busy() {
            return SheetFlow::Stay;
        }
        let Some(row) = self.rows.iter().find(|row| row.key == id) else {
            return SheetFlow::Stay;
        };
        let Some(target) = row.destination.target(&ops.state) else {
            ops.toast(tr("shareIntake.destinationUnavailable"), true);
            return SheetFlow::Stay;
        };
        if self.share.documents().is_empty() {
            return self.start(row.destination.clone(), ops);
        }
        if !hosts::host(&ops.state, &target.server_id).is_some_and(|host| host.connected()) {
            ops.toast(tr("shareIntake.connect"), true);
            return SheetFlow::Stay;
        }
        self.confirming = Some(row.destination.clone());
        let mut message = tr_args(
            "shareIntake.confirm",
            &[("host", &row.detail), ("session", &row.title)],
        );
        for file in self.share.documents() {
            message.push('\n');
            message.push_str(&file.name);
        }
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &tr("shareIntake.uploadTitle"),
            &message,
            &tr("shareIntake.upload"),
            false,
            "upload",
        )))
    }

    fn closed(&mut self, _cx: &mut Cx, ops: &mut SheetOps) {
        self.cancel(ops);
    }

    fn on_deliver(
        &mut self,
        _cx: &mut Cx,
        tag: &str,
        value: &Value,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if tag == "upload"
            && let Some(destination) = self.confirming.take()
            && value == true
        {
            return self.start(destination, ops);
        }
        SheetFlow::Stay
    }

    fn on_response(
        &mut self,
        _cx: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if tag != "share-upload" {
            return SheetFlow::Stay;
        }
        let Some(upload) = self.upload.take() else {
            return SheetFlow::Stay;
        };
        let files: Vec<_> = result
            .as_ref()
            .ok()
            .filter(|response| response["ok"] == true)
            .map(|response| j::array(&response["payload"], "files"))
            .unwrap_or_default()
            .iter()
            .filter(|file| file.is_object())
            .cloned()
            .collect();
        if files.len() != self.share.documents().len() {
            ops.toast(tr("shareIntake.uploadFailed"), true);
        }
        self.finish(upload.destination, upload.images, files, ops)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if !self.busy() && self.rows.len() > 8 {
            self.search.handle_event(cx, event, scope);
        }
        // Don't let a queued worker reply jump ahead of a Cancel release.
        self.poll_reply = !crate::common::is_user_input(event);
        SheetFlow::Stay
    }

    fn after_event(&mut self, _cx: &mut Cx, ops: &mut SheetOps) -> SheetFlow {
        if !self.poll_reply {
            return SheetFlow::Stay;
        }
        let Some((_, reply)) = self.import.as_ref() else {
            return SheetFlow::Stay;
        };
        let Ok(images) = reply.try_recv() else {
            return SheetFlow::Stay;
        };
        let (destination, _) = self.import.take().unwrap();
        let mut imported = Vec::new();
        let mut errors = Vec::new();
        for image in images {
            match image {
                Ok(image) => imported.push(image),
                Err(ImageImportError::InvalidFile(name)) => {
                    errors.push(format!("{name}: {}", tr("shareIntake.unreadable")));
                }
                Err(ImageImportError::Io(message)) => errors.push(message),
                Err(ImageImportError::InvalidClipboard) => {
                    errors.push(tr("shareIntake.unreadable"));
                }
            }
        }
        if !errors.is_empty() {
            ops.toast(errors.join("\n"), true);
        }
        self.attach(destination, imported, ops)
    }
}

fn add_to_draft(
    shell: &mut PsessShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    destination: Destination,
    text: &str,
    images: Vec<Value>,
    attachments: Vec<Value>,
) {
    // A removed host or newly archived session must not redirect content
    // to another tab, even if focus changed during import or upload.
    let Some(mut target) = destination.target(&ui.state) else {
        toast(shell, cx, tr("shareIntake.destinationUnavailable"), true);
        return;
    };
    let added = match destination {
        Destination::Conversation { .. } => {
            composer::append_shared_content(cx, &target, text, images, attachments)
        }
        Destination::NewSession { .. } => {
            target = target.with_id(uuid::Uuid::new_v4().to_string());
            target.data["creationDraft"]["prompt"] = json!(text);
            if let Some(panel) =
                panels::mount(cx, &shell.templates, std::rc::Rc::new(target.clone()))
                && panel
                    .widget
                    .as_workspace_panel()
                    .add_shared_files(images, attachments)
            {
                shell.data.panels.insert(target.key(), panel);
                true
            } else {
                false
            }
        }
    };
    if !added {
        toast(shell, cx, tr("shareIntake.destinationUnavailable"), true);
        return;
    }
    overlays::dismiss_all(shell, cx, ui);
    if shell.data.command_center_open
        && let Some(center) = &shell.data.command_center
    {
        panels::close_command_center(cx, center);
        shell.data.command_center_open = false;
        shell.data.router.reset(cx);
    }
    if shell.data.page.is_some() {
        close_page(shell, cx);
    }
    ui.push(UiEffect::OpenTab {
        target,
        placement: TabPlacement::Main,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_share_resolves_the_requested_host_not_a_matching_session_id() {
        use psess_gui_core::DirectorySnapshot;

        let mut state = CoreState::new(json!({"hosts": [
            {"serverId": "a", "directoryKey": 1, "status": "connected"},
            {"serverId": "b", "directoryKey": 2, "status": "disconnected"}
        ]}));
        for (directory_key, workspace) in [(1, "a-workspace"), (2, "b-workspace")] {
            Arc::make_mut(&mut state.directories).insert(
                directory_key,
                Arc::new(DirectorySnapshot {
                    agents: [Arc::new(json!({
                        "id": "same-id",
                        "workspaceId": workspace,
                        "cwd": "/same-path"
                    }))]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                }),
            );
        }
        let selected = Destination::Conversation {
            host: "b".into(),
            agent: "same-id".into(),
            workspace: "b-workspace".into(),
            cwd: "/same-path".into(),
            created_at: String::new(),
        };
        let target = selected.target(&state).unwrap();
        assert_eq!(target.server_id, "b");
        assert_eq!(target.workspace_id, "b-workspace");
        let moved = Destination::Conversation {
            host: "b".into(),
            agent: "same-id".into(),
            workspace: "another-workspace".into(),
            cwd: "/same-path".into(),
            created_at: String::new(),
        };
        assert!(moved.target(&state).is_none());
        let mut stale = selected.clone();
        if let Destination::Conversation { cwd, .. } = &mut stale {
            cwd.push_str("/sub");
        }
        assert!(stale.target(&state).is_none());
        if let Destination::Conversation {
            cwd, created_at, ..
        } = &mut stale
        {
            *cwd = "/same-path".into();
            *created_at = "2026-01-02T00:00:00Z".into();
        }
        assert!(stale.target(&state).is_none());
        Arc::make_mut(&mut state.directories).remove(&2);
        assert!(selected.target(&state).is_none());
    }

    #[test]
    fn image_share_does_not_follow_a_removed_hosts_connection_alias() {
        let state = CoreState::new(json!({"hosts": [
            {"serverId": "replacement", "connections": [{"id": "previous"}]}
        ]}));
        let destination = Destination::NewSession {
            host: "previous".into(),
        };
        assert!(destination.target(&state).is_none());
    }

    #[test]
    fn image_share_excludes_archived_and_child_sessions() {
        assert!(eligible_session(&json!({"id": "independent"})));
        assert!(!eligible_session(&json!({"id":"private", "internal":true})));
        assert!(!eligible_session(
            &json!({"id": "archived", "archivedAt": "2026-01-01"})
        ));
        assert!(!eligible_session(
            &json!({"id": "nested", "parentAgentId": "parent"})
        ));
        assert!(!eligible_session(
            &json!({"id": "nested", "labels": {"paseo.parent-agent-id": "parent"}})
        ));
        assert!(!eligible_session(&json!({})));
    }
}
