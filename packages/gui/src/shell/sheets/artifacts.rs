//! Host-side results. The sheet only holds metadata; previews and transfers belong to Files.
use super::{
    Field, FieldEvent, Sheet, SheetFlow, SheetOps, action_label, apply_ops, desk, hint, inbox,
    separator,
};
use crate::common::{
    PanelTarget, TabPlacement, UiContext, UiEffect, json as j, paint::rect, tr, tr_args,
};
use crate::features::{
    composer,
    files::{
        self, resolve, store,
        transfer::{TransferMode, TransferSource},
        ui::file_size,
    },
};
use crate::shell::{PaseoShell, hosts, ui::Ui};
use crate::theme::{ControlSize, control_height};
use chrono::{DateTime, Local, Utc};
use makepad_widgets::*;
use paseo_gui_core::CoreError;
use serde_json::{Value, json};

const PAGE_SIZE: usize = 12;

pub(crate) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let mut ops = SheetOps::new(ui);
    let mut shelf = Shelf {
        owner: format!("artifacts:{}", target.key()),
        target,
        page: Page::Browse,
        filter: Filter::Project,
        by_type: false,
        items: Vec::new(),
        visible: Vec::new(),
        recipients: Vec::new(),
        start: 0,
        recipient_start: 0,
        search: Field::new("", &tr("artifactShelf.search")),
        path: Field::new("", &tr("artifactShelf.path")),
        error: None,
        partial: false,
        no_history: false,
        busy: false,
    };
    shelf.load(&mut ops);
    let id = shell.data.overlays.open_sheet(Box::new(shelf));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Browse,
    Add,
    Detail(usize),
    Choose(usize),
    Review(usize, Option<usize>),
}

#[derive(Clone, Copy)]
enum Filter {
    Project,
    Session,
    Saved,
}

struct Item {
    path: String,
    kind: String,
    revision: String,
    size: u64,
    modified: i64,
    local: String,
    pin: Option<String>,
    saved: bool,
    session: bool,
}

impl Item {
    fn parse(row: &Value) -> Option<Self> {
        let missing = row["missing"] == true;
        let (size, modified, revision, kind) = if missing {
            (0, 0, "", "missing")
        } else {
            (
                row["size"].as_u64()?,
                row["modified"].as_i64()?,
                row["revision"].as_str()?,
                row["kind"].as_str()?,
            )
        };
        let local = if missing {
            String::new()
        } else {
            DateTime::<Utc>::from_timestamp_millis(modified)?
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        };
        Some(Self {
            path: row["path"].as_str()?.to_owned(),
            kind: kind.to_owned(),
            revision: revision.to_owned(),
            size,
            modified,
            local,
            pin: row["pin"].as_str().map(str::to_owned),
            saved: row["saved"] == true,
            session: row["session"] == true,
        })
    }

    fn group(&self, by_type: bool) -> &str {
        if by_type || self.kind == "missing" {
            &self.kind
        } else {
            self.local
                .split_once(' ')
                .map_or(self.local.as_str(), |(date, _)| date)
        }
    }

    fn label(&self) -> String {
        tr(&format!("artifactShelf.kinds.{}", self.kind))
    }

    fn description(&self) -> String {
        if self.kind == "missing" {
            return self.label();
        }
        let mut description = format!(
            "{} · {} · {}",
            self.label(),
            file_size(self.size),
            self.local
        );
        if self.saved {
            description.push_str(" · ");
            description.push_str(&tr("artifactShelf.saved"));
        }
        description
    }

    fn previewable(&self) -> bool {
        if matches!(self.kind.as_str(), "build" | "missing") {
            return false;
        }
        let ext = resolve::file_panel_extension(&self.path);
        if self.kind == "image" || ext == "svg" {
            return self.size <= files::service::PREVIEW_MAX_BYTES as u64
                && resolve::IMAGE_FILE_PANEL
                    .extensions
                    .is_some_and(|list| list.contains(&ext.as_str()));
        }
        !external_document(&ext)
            && resolve::file_text_presentation(self.size, resolve::editor_platform())
                != resolve::FileTextPresentation::Unsupported
    }
}

fn external_document(ext: &str) -> bool {
    matches!(
        ext,
        "pdf" | "doc" | "docx" | "xlsx" | "pptx" | "odt" | "ods" | "epub" | "rtf"
    )
}

fn attachment(cwd: &str, path: &str) -> Value {
    json!({"kind":"workspace_file", "path":files::remote_absolute(cwd, path),
        "selection":{"kind":"whole_file"}})
}

fn recipient(source: &PanelTarget, agent: &Value) -> bool {
    let id = j::text(agent, "id");
    !id.is_empty()
        && Some(id) != source.id.as_deref()
        && !hosts::is_archived(agent)
        && inbox::matches_target(agent, source)
}

struct Recipient {
    id: String,
    title: String,
}

struct Shelf {
    owner: String,
    target: PanelTarget,
    page: Page,
    filter: Filter,
    by_type: bool,
    items: Vec<Item>,
    visible: Vec<usize>,
    recipients: Vec<Recipient>,
    start: usize,
    recipient_start: usize,
    search: Field,
    path: Field,
    error: Option<String>,
    partial: bool,
    no_history: bool,
    busy: bool,
}

impl Shelf {
    fn request(&mut self, ops: &mut SheetOps, input: Value, tag: &str) {
        self.error = None;
        self.busy = desk::request(ops, &self.target, "artifacts", input, tag);
    }

    fn load(&mut self, ops: &mut SheetOps) {
        self.request(ops, json!({"action":"list"}), "list");
    }

    fn arrange(&mut self) {
        self.start = 0;
        let query = self.search.text().trim().to_lowercase();
        let items = &self.items;
        self.visible.clear();
        for (index, item) in items.iter().enumerate() {
            let included = match self.filter {
                Filter::Project => true,
                Filter::Session => item.session,
                Filter::Saved => item.saved,
            };
            if included && (query.is_empty() || item.path.to_lowercase().contains(&query)) {
                self.visible.push(index);
            }
        }
        self.visible.sort_unstable_by(|&a, &b| {
            let (a, b) = (&items[a], &items[b]);
            let group = if self.by_type {
                a.kind.cmp(&b.kind)
            } else {
                (a.kind == "missing").cmp(&(b.kind == "missing"))
            };
            group
                .then_with(|| b.modified.cmp(&a.modified))
                .then_with(|| a.path.cmp(&b.path))
        });
    }

    fn choose(&mut self, index: usize, ops: &SheetOps) {
        let Some((host, _)) = inbox::session_owner(&ops.state, &self.target) else {
            self.error = Some(tr("work.unavailable"));
            return;
        };
        self.recipients = host
            .agents()
            .filter(|a| recipient(&self.target, a))
            .map(|agent| {
                let id = j::text(agent, "id");
                let name = j::text(agent, "title");
                let title = if name.is_empty() {
                    id.to_owned()
                } else {
                    format!("{} · {}", name.chars().take(90).collect::<String>(), id)
                };
                Recipient {
                    id: id.to_owned(),
                    title,
                }
            })
            .collect();
        self.recipient_start = 0;
        self.page = Page::Choose(index);
    }

    fn stage(
        &self,
        cx: &mut Cx,
        ops: &mut SheetOps,
        index: usize,
        to: Option<usize>,
    ) -> Result<UiEffect, String> {
        let source = &self.target;
        let (_, agent) =
            inbox::session_owner(&ops.state, source).ok_or_else(|| tr("work.unavailable"))?;
        let file = attachment(&source.cwd, &self.items[index].path);
        if let Some(to) = to {
            let id = &self.recipients[to].id;
            let target = inbox::session(&ops.state, &source.server_id, id)
                .filter(|target| {
                    target.workspace_id == source.workspace_id
                        && target.cwd == source.cwd
                        && target.id != source.id
                })
                .ok_or_else(|| tr("work.unavailable"))?;
            let key = composer::drafts::draft_key(&target.server_id, &target.workspace_id, id);
            let busy = composer::service::with(|svc| {
                svc.is_sending(&key) || svc.handoff_active(&target.server_id, id)
            });
            if busy || !composer::append_shared_content(cx, &target, "", Vec::new(), vec![file]) {
                return Err(tr("artifactShelf.draftBusy"));
            }
            return Ok(UiEffect::OpenTab {
                target,
                placement: TabPlacement::Main,
            });
        }
        Ok(UiEffect::OpenDraft {
            host_id: source.server_id.clone(),
            workspace_id: source.workspace_id.clone(),
            cwd: source.cwd.clone(),
            draft_id: uuid::Uuid::new_v4().to_string(),
            title: tr("artifactShelf.new"),
            data: json!({"config":{"cwd":source.cwd, "provider":agent["provider"]},
                "attachments":[file], "attachmentIntentId":uuid::Uuid::new_v4().to_string()}),
        })
    }

    fn transfer(&self, ops: &mut SheetOps, item: &Item, mode: TransferMode) {
        let target = self.target.clone();
        let owner = self.owner.clone();
        let path = item.path.clone();
        let source = TransferSource::Reviewed(item.revision.clone());
        ops.run(move |_, _, ui| {
            store::with(|s| {
                if !s.transfers.iter().any(|t| t.owner == owner) {
                    s.start_transfer(
                        ui,
                        &owner,
                        &target.server_id,
                        &target.cwd,
                        &path,
                        mode,
                        None,
                        source,
                    );
                }
            });
        });
    }
}

impl Sheet for Shelf {
    fn title(&self) -> String {
        tr(match self.page {
            Page::Browse => "desk.artifacts",
            Page::Add => "artifactShelf.add",
            Page::Detail(_) => "artifactShelf.detail",
            Page::Choose(_) => "artifactShelf.choose",
            Page::Review(..) => "artifactShelf.review",
        })
    }

    fn max_width(&self) -> f64 {
        580.0
    }

    fn can_go_back(&self) -> bool {
        !self.busy && self.page != Page::Browse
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
        let mut top = y;
        macro_rules! info {
            ($text:expr) => {
                top += hint(ui, cx, x, top, w, $text, false)
            };
        }
        macro_rules! action {
            ($id:expr, $text:expr, $icon:expr) => {{
                top += action_label(
                    ui,
                    cx,
                    rect(x, top, w, 0.0),
                    interactive.then_some($id),
                    $text,
                    Some($icon),
                    false,
                    None,
                )
                .size
                .y;
            }};
        }
        if let Some(error) = &self.error {
            top += hint(ui, cx, x, top, w, error, true);
        }
        if self.busy {
            info!(&tr("work.loading"));
            return top - y;
        }
        let progress = store::with(|s| {
            s.transfers
                .iter()
                .find(|t| t.owner == self.owner)
                .map(|t| (t.id, t.name.clone(), t.received, t.total))
        });
        if let Some((id, name, received, total)) = &progress {
            info!(&format!(
                "{name} · {} / {}",
                file_size(*received),
                file_size(*total)
            ));
            action!(&format!("cancel:{id}"), &tr("artifactShelf.cancel"), "x");
            top += separator(ui, cx, x, top, w);
        }
        match self.page {
            Page::Browse => {
                let field_h = control_height(ControlSize::Md);
                self.search.draw(cx, scope, rect(x, top, w, field_h));
                top += field_h + 6.0;
                action!(
                    "filter",
                    &tr(match self.filter {
                        Filter::Project => "artifactShelf.project",
                        Filter::Session => "artifactShelf.session",
                        Filter::Saved => "artifactShelf.savedOnly",
                    }),
                    "filter"
                );
                action!(
                    "group",
                    &tr(if self.by_type {
                        "artifactShelf.byType"
                    } else {
                        "artifactShelf.byDate"
                    }),
                    "list-filter"
                );
                action!("add", &tr("artifactShelf.add"), "plus");
                action!("refresh", &tr("artifactShelf.refresh"), "refresh-cw");
                info!(&tr("artifactShelf.sources"));
                if self.partial {
                    info!(&tr("artifactShelf.partial"));
                }
                if self.no_history {
                    info!(&tr("artifactShelf.history"));
                }
                if self.visible.is_empty() && self.error.is_none() {
                    info!(&tr("artifactShelf.empty"));
                }
                if self.start > 0 {
                    action!("prev", &tr("artifactShelf.previous"), "arrow-left");
                }
                let mut group = None;
                for &index in self.visible.iter().skip(self.start).take(PAGE_SIZE) {
                    let item = &self.items[index];
                    let next = item.group(self.by_type);
                    if group != Some(next) {
                        top += separator(ui, cx, x, top, w);
                        if self.by_type || item.kind == "missing" {
                            info!(&item.label());
                        } else {
                            info!(next);
                        }
                        group = Some(next);
                    }
                    let icon = if item.kind == "image" {
                        "image"
                    } else {
                        "file-text"
                    };
                    let name = if item.path.chars().nth(110).is_some() {
                        item.path.rsplit('/').next().unwrap_or(&item.path)
                    } else {
                        &item.path
                    };
                    action!(&format!("item:{index}"), name, icon);
                    info!(&item.description());
                }
                if self.start + PAGE_SIZE < self.visible.len() {
                    action!("next", &tr("artifactShelf.next"), "arrow-right");
                }
            }
            Page::Add => {
                info!(&self.target.cwd);
                info!(&tr("artifactShelf.pathHint"));
                let field_h = control_height(ControlSize::Md);
                self.path.draw(cx, scope, rect(x, top, w, field_h));
                top += field_h + 8.0;
                action!("save", &tr("artifactShelf.save"), "check");
            }
            Page::Detail(index) => {
                let item = &self.items[index];
                info!(&self.target.cwd);
                info!(&item.path);
                info!(&item.description());
                top += separator(ui, cx, x, top, w);
                if item.kind != "missing" {
                    if item.previewable() {
                        action!("open", &tr("artifactShelf.preview"), "file-text");
                    } else {
                        info!(&tr("artifactShelf.noPreview"));
                        #[cfg(not(target_arch = "wasm32"))]
                        if progress.is_none()
                            && external_document(&resolve::file_panel_extension(&item.path))
                        {
                            action!("external", &tr("artifactShelf.external"), "file");
                        }
                    }
                    if progress.is_none() {
                        if cfg!(target_arch = "wasm32")
                            && item.size > files::service::PREVIEW_MAX_BYTES as u64
                        {
                            info!(&tr("artifactShelf.webLimit"));
                        } else {
                            action!(
                                "download",
                                &tr("workspace.fileActions.download"),
                                "download"
                            );
                        }
                    }
                    action!("choose", &tr("artifactShelf.choose"), "paperclip");
                    if item.pin.is_none() {
                        action!("pin", &tr("artifactShelf.save"), "plus");
                    }
                }
                if item.pin.is_some() {
                    action!("remove", &tr("artifactShelf.remove"), "x");
                    info!(&tr("artifactShelf.removeHint"));
                }
            }
            Page::Choose(index) => {
                info!(&self.items[index].path);
                info!(&tr("artifactShelf.destinationHint"));
                action!("new", &tr("artifactShelf.new"), "plus");
                if self.recipient_start > 0 {
                    action!("prev", &tr("artifactShelf.previous"), "arrow-left");
                }
                for (i, target) in self
                    .recipients
                    .iter()
                    .enumerate()
                    .skip(self.recipient_start)
                    .take(PAGE_SIZE)
                {
                    action!(&format!("to:{i}"), &target.title, "message-square");
                }
                if self.recipient_start + PAGE_SIZE < self.recipients.len() {
                    action!("next", &tr("artifactShelf.next"), "arrow-right");
                }
            }
            Page::Review(index, to) => {
                let destination = to
                    .map(|i| self.recipients[i].title.clone())
                    .unwrap_or_else(|| tr("artifactShelf.new"));
                info!(&tr_args("artifactShelf.to", &[("name", &destination)]));
                info!(&files::remote_absolute(
                    &self.target.cwd,
                    &self.items[index].path
                ));
                info!(&self.items[index].description());
                info!(&tr("artifactShelf.reviewHint"));
                action!("stage", &tr("artifactShelf.stage"), "paperclip");
            }
        }
        top - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.busy {
            return SheetFlow::Stay;
        }
        self.error = None;
        if let Some(transfer) = id
            .strip_prefix("cancel:")
            .and_then(|id| id.parse::<u64>().ok())
        {
            let owner = self.owner.clone();
            ops.run(move |_, _, ui| {
                store::with(|s| {
                    if s.transfers
                        .iter()
                        .any(|t| t.id == transfer && t.owner == owner)
                    {
                        s.cancel_transfer(ui, transfer);
                    }
                })
            });
            return SheetFlow::Stay;
        }
        match (self.page, id) {
            (Page::Detail(_) | Page::Add, "sheet:back") => self.page = Page::Browse,
            (Page::Choose(i), "sheet:back") => self.page = Page::Detail(i),
            (Page::Review(i, _), "sheet:back") => self.page = Page::Choose(i),
            (Page::Browse, "refresh") => self.load(ops),
            (Page::Browse, "add") => {
                self.page = Page::Add;
                self.path.focus(cx);
            }
            (Page::Browse, "group") => {
                self.by_type = !self.by_type;
                self.arrange();
            }
            (Page::Browse, "filter") => {
                self.filter = match self.filter {
                    Filter::Project => Filter::Session,
                    Filter::Session => Filter::Saved,
                    Filter::Saved => Filter::Project,
                };
                self.arrange();
            }
            (Page::Browse, "prev") => self.start = self.start.saturating_sub(PAGE_SIZE),
            (Page::Browse, "next") if self.start + PAGE_SIZE < self.visible.len() => self.start += PAGE_SIZE,
            (Page::Choose(_), "prev") => self.recipient_start = self.recipient_start.saturating_sub(PAGE_SIZE),
            (Page::Choose(_), "next") if self.recipient_start + PAGE_SIZE < self.recipients.len() => self.recipient_start += PAGE_SIZE,
            (Page::Browse, _) => {
                if let Some(i) = id.strip_prefix("item:").and_then(|n| n.parse().ok())
                    && self.visible.contains(&i)
                {
                    self.page = Page::Detail(i);
                }
            }
            (Page::Add, "save") => {
                let path = self.path.text();
                if path.trim().is_empty() || path.len() > 4096 {
                    self.error = Some(tr("artifactShelf.invalidPath"));
                } else {
                    self.request(ops, json!({"action":"add", "path":path.trim()}), "add");
                }
            }
            (Page::Detail(i), "pin") => self.request(
                ops,
                json!({"action":"add", "path":self.items[i].path, "revision":self.items[i].revision}),
                "add",
            ),
            (Page::Detail(i), "remove") => self.request(ops, json!({"action":"remove", "pin":self.items[i].pin}), "remove"),
            (Page::Detail(i), "choose") => self.choose(i, ops),
            (Page::Choose(i), "new") => self.page = Page::Review(i, None),
            (Page::Choose(i), _) => {
                if let Some(to) = id.strip_prefix("to:").and_then(|n| n.parse::<usize>().ok())
                    && to < self.recipients.len()
                {
                    self.page = Page::Review(i, Some(to));
                }
            }
            (Page::Detail(i), "open" | "download" | "external") | (Page::Review(i, _), "stage") => {
                let item = &self.items[i];
                self.request(ops, json!({"action":"resolve", "path":item.path, "revision":item.revision}), id);
            }
            _ => {}
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if !self.busy {
            match self.page {
                Page::Browse => {
                    if let Some(FieldEvent::Changed(_) | FieldEvent::Returned(_)) =
                        self.search.handle_event(cx, event, scope)
                    {
                        self.arrange();
                    }
                }
                Page::Add if self.path.handle_event(cx, event, scope).is_some() => {
                    self.error = None;
                }
                _ => {}
            }
        }
        SheetFlow::Stay
    }

    fn on_response(
        &mut self,
        cx: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        self.busy = false;
        let data = match desk::result(ops, &self.target, result) {
            Ok(data) => data,
            Err(error) => {
                self.error = Some(error);
                return SheetFlow::Stay;
            }
        };
        match tag {
            "list" => {
                let Some(items) = data["items"]
                    .as_array()
                    .and_then(|rows| rows.iter().map(Item::parse).collect::<Option<Vec<_>>>())
                else {
                    self.error = Some(tr("artifactShelf.invalid"));
                    return SheetFlow::Stay;
                };
                self.items = items;
                self.partial = data["partial"] == true;
                self.no_history = data["historyUnavailable"] == true;
                self.arrange();
            }
            "add" | "remove" => {
                if data["saved"] != true {
                    self.error = Some(tr("artifactShelf.invalid"));
                    return SheetFlow::Stay;
                }
                if tag == "add" {
                    self.path.set_text(cx, "");
                    self.search.set_text(cx, "");
                    self.filter = Filter::Saved;
                }
                ops.toast(
                    tr(if tag == "add" {
                        "artifactShelf.added"
                    } else {
                        "artifactShelf.removed"
                    }),
                    false,
                );
                self.page = Page::Browse;
                self.load(ops);
            }
            _ => {
                let (index, to) = match self.page {
                    Page::Detail(index) if matches!(tag, "open" | "download" | "external") => {
                        (index, None)
                    }
                    Page::Review(index, to) if tag == "stage" => (index, to),
                    _ => return SheetFlow::Stay,
                };
                let item = &self.items[index];
                if data["path"] != item.path || data["revision"] != item.revision {
                    self.error = Some(tr("artifactShelf.changed"));
                    return SheetFlow::Stay;
                }
                match tag {
                    "open" => {
                        let target = PanelTarget::new(
                            "file",
                            &self.target.server_id,
                            &self.target.workspace_id,
                            &self.target.cwd,
                        )
                        .with_id(&item.path)
                        .with_data(json!({"path":item.path}));
                        inbox::open_destination(
                            ops,
                            UiEffect::OpenTab {
                                target,
                                placement: TabPlacement::Main,
                            },
                        );
                        return SheetFlow::Close;
                    }
                    "download" => self.transfer(ops, item, TransferMode::Save),
                    #[cfg(not(target_arch = "wasm32"))]
                    "external" => self.transfer(ops, item, TransferMode::Open),
                    "stage" => match self.stage(cx, ops, index, to) {
                        Ok(effect) => {
                            inbox::open_destination(ops, effect);
                            return SheetFlow::Close;
                        }
                        Err(error) => self.error = Some(error),
                    },
                    _ => self.error = Some(tr("artifactShelf.invalid")),
                }
            }
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_attachment_uses_host_paths_not_client_paths_or_bytes() {
        let file = attachment(r"C:\Project", "out/new report.pdf");
        assert_eq!(file["path"], r"C:\Project\out\new report.pdf");
        let wire = composer::attachments::wire_attachment(&file);
        assert_eq!(
            wire["text"],
            r"Workspace file: C:\Project\out\new report.pdf"
        );
    }

    #[test]
    fn recipient_must_be_another_visible_session_in_the_same_checkout() {
        let source = PanelTarget::new("agent", "host", "w", "/repo").with_id("self");
        let mut agent = json!({"id":"another","workspaceId":"w","cwd":"/repo"});
        assert!(recipient(&source, &agent));
        for (key, value) in [
            ("id", json!("self")),
            ("workspaceId", json!("elsewhere")),
            ("cwd", json!("/elsewhere")),
            ("archivedAt", json!("today")),
            ("internal", json!(true)),
        ] {
            let previous = agent[key].take();
            agent[key] = value;
            assert!(!recipient(&source, &agent));
            agent[key] = previous;
        }
    }

    #[test]
    fn native_previews_exclude_executables_and_oversize_images() {
        let mut row =
            json!({"path":"report.PNG","kind":"image","size":5000,"modified":1234,"revision":"r"});
        assert!(Item::parse(&row).unwrap().previewable());
        row["size"] = json!(files::service::PREVIEW_MAX_BYTES + 1);
        assert!(!Item::parse(&row).unwrap().previewable());
        row["size"] = json!(20);
        row["kind"] = json!("build");
        row["path"] = json!("app.exe");
        assert!(!Item::parse(&row).unwrap().previewable());
    }
}
