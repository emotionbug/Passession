//! Session-bound device lab. Selection never installs or launches a build. Only
//! the exact preview acknowledged by the owner may be submitted for execution.
use super::{
    ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, apply_ops, desk, inbox, workflows::Body,
};
use crate::common::{PanelTarget, UiContext, json as j, tr};
use crate::shell::{PsessShell, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};
use uuid::Uuid;

const PAGE_SIZE: usize = 8;
fn label(key: &str) -> String {
    tr(&format!("devices.{key}"))
}
fn plain(text: &str) -> String {
    text.chars().take(1024).map(|c|if c.is_control() || matches!(c,'\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{feff}') {'�'} else {c}).collect()
}
fn text(value: &Value, key: &str) -> String {
    plain(j::text(value, key))
}
fn device_label(device: &Value) -> String {
    let platform = if device["platform"] == "android" {
        "Android"
    } else {
        "iOS"
    };
    format!(
        "{platform} · {} · {}",
        text(device, "name"),
        text(device, "id")
    )
}
fn build_label(build: &Value) -> String {
    format!(
        "{} · {} ({}) · {} B\n{}\nSHA-256: {}",
        text(build, "package"),
        text(build, "version"),
        text(build, "code"),
        build["bytes"].as_u64().unwrap_or_default(),
        text(build, "path"),
        text(build, "sha256")
    )
}
fn image_label(image: &Value) -> String {
    format!(
        "{} × {} · {} B\nSHA-256: {}",
        image["width"].as_u64().unwrap_or_default(),
        image["height"].as_u64().unwrap_or_default(),
        image["bytes"].as_u64().unwrap_or_default(),
        text(image, "sha256")
    )
}
fn same_build(entry: &Value, device: &Value, build: &Value) -> bool {
    entry["device"]["id"] == device["id"]
        && entry["device"]["platform"] == device["platform"]
        && entry["build"]["sha256"] == build["sha256"]
        && build["sha256"].is_string()
}
fn matches_preview(intent: &Value, data: &Value) -> bool {
    let plan = &data["plan"];
    data["token"].as_str().is_some_and(|t| !t.is_empty())
        && matches!(
            plan["kind"].as_str(),
            Some("install" | "launch" | "capture" | "import")
        )
        && ["device", "build", "kind", "revision", "source"]
            .iter()
            .all(|key| plan[*key] == intent[*key])
        && (plan["kind"] != "import" || plan["image"]["sha256"].is_string())
}
fn index(value: &str, prefix: &str) -> Option<usize> {
    value.strip_prefix(prefix)?.parse().ok()
}

pub(super) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some((host, _)) = inbox::session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let Some(project) = desk::project(host, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Devices {
        project: project.to_owned(),
        host: host.display_label(),
        visual: host.supports("missionControl"),
        target,
        page: Page::List,
        data: Value::Null,
        device: Value::Null,
        build: Value::Null,
        operation: String::new(),
        pending: false,
        cancelling: false,
        approval: None,
        intent: Value::Null,
        error: None,
        path: Field::new("", "artifacts/native/…"),
        screenshot: Field::new("", "screens/…png"),
        note: Field::new("", &label("noteHint")),
    };
    let mut ops = SheetOps::new(ui);
    sheet.send(&mut ops, "list", json!({}));
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    List,
    Builds,
    Lab,
    Manual(usize),
    Import,
    History(usize),
    Entry(usize, usize),
}
struct Devices {
    target: PanelTarget,
    host: String,
    project: String,
    visual: bool,
    data: Value,
    device: Value,
    build: Value,
    page: Page,
    pending: bool,
    cancelling: bool,
    operation: String,
    intent: Value,
    approval: Option<String>,
    error: Option<String>,
    path: Field,
    screenshot: Field,
    note: Field,
}

impl Devices {
    fn owns(&self, ops: &SheetOps, project: &Value) -> bool {
        project.as_str() == Some(self.project.as_str())
            && inbox::session_owner(&ops.state, &self.target).is_some_and(|(host, _)| {
                desk::project(host, &self.target) == Some(self.project.as_str())
            })
    }
    fn send(&mut self, ops: &mut SheetOps, action: &str, mut input: Value) {
        if action != "list" && !self.owns(ops, &self.data["projectId"]) {
            self.error = Some(tr("work.unavailable"));
            return;
        }
        self.operation = Uuid::new_v4().to_string();
        input["operation"] = json!(self.operation);
        input["action"] = json!(action);
        input["projectId"] = json!(self.project);
        input["revision"] = self.data["revision"].clone();
        if !matches!(action, "list" | "confirm") {
            input["device"] = self.device.clone();
            input["build"] = self.build.clone();
        }
        self.pending = desk::request(ops, &self.target, "devices", input.clone(), action);
        self.intent = input;
        if !self.pending {
            self.error = Some(tr("work.unavailable"));
        }
    }
    fn cancel(&mut self, ops: &mut SheetOps) {
        if !self.cancelling && (self.pending || self.approval.is_some()) {
            self.cancelling = desk::request(
                ops,
                &self.target,
                "devices",
                json!({"action":"cancel","operation":self.operation,"token":self.approval}),
                "cancel",
            ) && self.pending;
        }
        self.approval = None;
    }
    fn back(&mut self) {
        self.page = match self.page {
            Page::Entry(offset, _) => Page::History(offset),
            Page::History(_) if self.build.is_null() => Page::List,
            Page::History(_) | Page::Manual(_) | Page::Import => Page::Lab,
            Page::Lab => {
                self.build = Value::Null;
                Page::Builds
            }
            _ => {
                self.device = Value::Null;
                Page::List
            }
        };
    }
    fn latest(&self, kind: &str) -> Option<&Value> {
        j::array(&self.data, "entries")
            .iter()
            .find(|e| e["kind"] == kind && same_build(e, &self.device, &self.build))
    }
    fn confirm(&mut self, ops: &SheetOps, data: &Value) -> SheetFlow {
        if !matches_preview(&self.intent, data) {
            self.error = Some(label("changed"));
            return SheetFlow::Stay;
        }
        let plan = &data["plan"];
        let kind = j::text(plan, "kind");
        let title = label(kind);
        let mut message = format!(
            "{}\n{}\n{}\n\n{}\n\n{}",
            plain(&self.host),
            plain(&self.target.cwd),
            device_label(&self.device),
            build_label(&self.build),
            label(&format!("{kind}Confirm"))
        );
        if kind == "import" {
            message.push_str(&format!(
                "\n{}\n{}",
                text(plan, "source"),
                image_label(&plan["image"])
            ));
        }
        if self.device["platform"] == "ios" && kind == "launch" {
            message.push_str(&format!("\n{}", label("iosReceipt")));
        }
        let token = j::text(data, "token");
        self.approval = Some(token.into());
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &title,
            &message,
            &title,
            kind == "install",
            token,
        )))
    }
    fn list(&self, body: &mut Body) {
        body.note(
            &format!("{}\n{}", plain(&self.host), plain(&self.target.cwd)),
            false,
        );
        body.note(&label("intro"), false);
        for (key, missing) in [("android", "noAdb"), ("aapt", "noAapt"), ("ios", "noApple")] {
            if self.data[key] != true {
                body.note(&label(missing), true);
            }
        }
        if self.data["ios"] == true && self.data["simulators"] != true {
            body.note(&label("noSim"), true);
        }
        let devices = j::array(&self.data, "devices");
        if devices.is_empty() {
            body.note(&label("empty"), false);
        }
        for (i, d) in devices.iter().enumerate() {
            let ready = d["state"] == "ready" && d["simulator"] != true;
            let status = if d["simulator"] == true {
                label("simulator")
            } else {
                label(j::text(d, "state"))
            };
            body.note(&device_label(d), false);
            if ready {
                body.action(&format!("device:{i}"), "chevron-right", &status);
            } else {
                body.note(&status, true);
            }
        }
        body.divider();
        body.action("list", "refresh-cw", &label("refresh"));
        body.action("history", "history", &label("history"));
        if self.visual {
            body.action("visual", "image", &tr("desk.visual"));
        }
        body.action("artifacts", "book-open", &tr("desk.artifacts"));
        body.action("verification", "check", &tr("desk.verification"));
    }
    fn lab(&self, body: &mut Body) {
        body.note(&build_label(&self.build), false);
        body.action("copyHash", "copy", &label("copyHash"));
        if self.device["platform"] == "ios" {
            body.note(&label("iosReceipt"), false);
        }
        for (kind, icon) in [
            ("check", "check"),
            ("install", "download"),
            ("launch", "play"),
        ] {
            let mut title = label(kind);
            if let Some(entry) = self.latest(kind) {
                title.push_str(&format!(" · {}", label(j::text(entry, "status"))));
            }
            body.action(kind, icon, &title);
        }
        body.divider();
        body.note(&label("manualHint"), false);
        for (i, case) in j::array(&self.data, "cases").iter().enumerate() {
            let Some(key) = case.as_str() else {
                continue;
            };
            let state = self
                .latest(key)
                .map_or("untested", |entry| j::text(entry, "status"));
            let text = format!("{} · {}", label(state), label(key));
            body.action(
                &format!("case:{i}"),
                if state == "pass" {
                    "check"
                } else {
                    "chevron-right"
                },
                &text,
            );
        }
        body.divider();
        if self.device["platform"] == "android" {
            body.action("capture", "image", &label("capture"));
        }
        body.action("openImport", "image", &label("import"));
        body.action("history", "history", &label("buildHistory"));
        body.action("list", "refresh-cw", &label("refresh"));
    }
    fn history(&self, body: &mut Body, offset: usize) {
        body.note(&label("retention"), false);
        let mut rows = j::array(&self.data, "entries")
            .iter()
            .enumerate()
            .filter(|(_, e)| self.build.is_null() || same_build(e, &self.device, &self.build))
            .skip(offset)
            .peekable();
        if offset > 0 {
            body.action("previous", "chevron-left", &label("previous"));
        }
        if rows.peek().is_none() {
            body.note(&label("noHistory"), false);
        }
        for (i, entry) in rows.by_ref().take(PAGE_SIZE) {
            body.note(
                &format!(
                    "{} · {} ({})\n{}",
                    text(entry, "at"),
                    text(&entry["build"], "version"),
                    text(&entry["build"], "code"),
                    device_label(&entry["device"])
                ),
                false,
            );
            body.action(
                &format!("entry:{i}"),
                "chevron-right",
                &format!(
                    "{} · {}",
                    label(j::text(entry, "status")),
                    label(j::text(entry, "kind"))
                ),
            );
        }
        if rows.peek().is_some() {
            body.action("next", "chevron-right", &label("next"));
        }
    }
    fn detail(&self, body: &mut Body, i: usize) {
        let entry = &self.data["entries"][i];
        body.note(
            &format!(
                "{}\n{}\n{}",
                text(entry, "at"),
                device_label(&entry["device"]),
                build_label(&entry["build"])
            ),
            false,
        );
        let state = j::text(entry, "status");
        body.note(
            &format!("{} · {}", label(j::text(entry, "kind")), label(state)),
            state != "pass",
        );
        if state == "unknown" {
            body.note(&label("uncertain"), true);
        }
        if state == "fail" && entry["kind"] == "check" {
            body.note(&label("mismatch"), true);
        }
        if !j::text(entry, "note").is_empty() {
            body.note(&text(entry, "note"), false);
        }
        body.action("copyHash", "copy", &label("copyHash"));
        if entry["image"].is_object() {
            body.note(&image_label(&entry["image"]), false);
            body.note(&text(&entry["image"], "path"), false);
            body.action("copyPath", "copy", &label("copyPath"));
            if self.visual {
                body.action("visual", "image", &tr("desk.visual"));
            }
        }
    }
}

impl Sheet for Devices {
    fn title(&self) -> String {
        match self.page {
            Page::List => tr("desk.devices"),
            Page::Builds => label("builds"),
            Page::Lab => label("lab"),
            Page::Manual(_) => label("manual"),
            Page::Import => label("import"),
            Page::History(_) | Page::Entry(_, _) => label("history"),
        }
    }
    fn can_go_back(&self) -> bool {
        !self.pending && self.approval.is_none() && self.page != Page::List
    }
    fn max_width(&self) -> f64 {
        570.0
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
        let mut body = Body {
            ui,
            cx,
            x,
            y,
            w,
            interactive: interactive && self.approval.is_none(),
        };
        if let Some(error) = &self.error {
            body.note(error, true);
            if self.page != Page::List {
                body.action("list", "refresh-cw", &label("refresh"));
            }
        }
        if self.pending {
            body.note(&tr("teams.pending"), false);
            if !self.cancelling {
                body.action("stop", "x", &tr("common.actions.cancel"));
            }
        } else if self.data.is_null() {
            body.action("list", "refresh-cw", &tr("teams.retry"));
        } else {
            if !matches!(self.page, Page::List | Page::Entry(_, _) | Page::History(_)) {
                body.note(&device_label(&self.device), false);
            }
            match self.page {
                Page::List => self.list(&mut body),
                Page::Builds => {
                    let android = self.device["platform"] == "android";
                    body.note(&plain(&self.target.cwd), false);
                    body.note(&label(if android { "apkHint" } else { "ipaHint" }), false);
                    for (i, build) in j::array(&self.data, "builds").iter().enumerate() {
                        if let Some(path) = build
                            .as_str()
                            .filter(|s| s.ends_with(if android { ".apk" } else { ".ipa" }))
                        {
                            body.action(
                                &format!("build:{i}"),
                                "chevron-right",
                                &plain(path.rsplit('/').next().unwrap_or(path)),
                            );
                        }
                    }
                    body.field(scope, &mut self.path, &label("relative"), false);
                    body.action("inspect", "search", &label("inspect"));
                }
                Page::Lab => self.lab(&mut body),
                Page::Manual(i) => {
                    body.note(&build_label(&self.build), false);
                    let key = self.data["cases"][i].as_str().unwrap_or_default();
                    body.note(&label(&format!("{key}Hint")), false);
                    body.field(scope, &mut self.note, &label("note"), false);
                    for (state, icon) in [("pass", "check"), ("fail", "x"), ("blocked", "minus")] {
                        body.action(state, icon, &label(state));
                    }
                }
                Page::Import => {
                    body.note(&plain(&self.target.cwd), false);
                    body.note(&label("importHint"), false);
                    body.field(scope, &mut self.screenshot, &label("relative"), false);
                    body.action("import", "image", &label("import"));
                }
                Page::History(offset) => self.history(&mut body, offset),
                Page::Entry(_, i) => self.detail(&mut body, i),
            }
        }
        body.y - y
    }
    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending || self.approval.is_some() {
            if id == "stop" {
                self.cancel(ops);
            }
            return SheetFlow::Stay;
        }
        self.error = None;
        match id {
            "sheet:back" => self.back(),
            "list" => self.send(ops, "list", json!({})),
            "history" => self.page = Page::History(0),
            "inspect" => self.send(ops, "inspect", json!({"path":self.path.text().trim()})),
            "check" => self.send(ops, "check", json!({})),
            "openImport" => self.page = Page::Import,
            "install" | "launch" | "capture" | "import" => {
                let source = if id == "import" {
                    self.screenshot.text().trim().to_owned()
                } else {
                    String::new()
                };
                self.send(ops, "preview", json!({"kind":id,"source":source}));
            }
            "pass" | "fail" | "blocked" => {
                if let Page::Manual(i) = self.page {
                    self.send(ops,"manual",json!({"kind":self.data["cases"][i],"status":id,"note":self.note.text().trim()}));
                }
            }
            "copyHash" | "copyPath" => {
                let value = match self.page {
                    Page::Entry(_, i) if id == "copyPath" => {
                        j::text(&self.data["entries"][i]["image"], "path")
                    }
                    Page::Entry(_, i) => j::text(&self.data["entries"][i]["build"], "sha256"),
                    _ => j::text(&self.build, "sha256"),
                };
                if !value.is_empty() {
                    cx.copy_to_clipboard(value);
                    ops.toast(label("copied"), false);
                }
            }
            "visual" if self.visual && self.owns(ops, &self.data["projectId"]) => {
                desk::launch(ops, self.target.clone(), "visual");
                return SheetFlow::Close;
            }
            "artifacts" | "verification" => {
                desk::launch(
                    ops,
                    self.target.clone(),
                    if id == "artifacts" {
                        "artifacts"
                    } else {
                        "verification"
                    },
                );
                return SheetFlow::Close;
            }
            _ => match self.page {
                Page::List => {
                    if let Some(d) = index(id, "device:")
                        .and_then(|i| self.data["devices"].get(i))
                        .filter(|d| d["state"] == "ready" && d["simulator"] != true)
                    {
                        self.device = d.clone();
                        self.build = Value::Null;
                        self.path.set_text(cx, "");
                        self.page = Page::Builds;
                    }
                }
                Page::Builds => {
                    if let Some(path) = index(id, "build:")
                        .and_then(|i| self.data["builds"].get(i))
                        .and_then(Value::as_str)
                    {
                        self.path.set_text(cx, path);
                        self.send(ops, "inspect", json!({"path":self.path.text()}));
                    }
                }
                Page::Lab => {
                    if let Some(i) =
                        index(id, "case:").filter(|i| *i < j::array(&self.data, "cases").len())
                    {
                        self.note.set_text(cx, "");
                        self.page = Page::Manual(i);
                    }
                }
                Page::History(offset) => match id {
                    "previous" => self.page = Page::History(offset.saturating_sub(PAGE_SIZE)),
                    "next" => self.page = Page::History(offset + PAGE_SIZE),
                    _ => {
                        if let Some(i) = index(id, "entry:")
                            .filter(|i| *i < j::array(&self.data, "entries").len())
                        {
                            self.page = Page::Entry(offset, i);
                        }
                    }
                },
                _ => {}
            },
        }
        SheetFlow::Stay
    }
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if !self.pending && self.approval.is_none() {
            let field = match self.page {
                Page::Builds => &mut self.path,
                Page::Manual(_) => &mut self.note,
                Page::Import => &mut self.screenshot,
                _ => return SheetFlow::Stay,
            };
            field.handle_event(cx, event, scope);
        }
        SheetFlow::Stay
    }
    fn on_deliver(
        &mut self,
        _cx: &mut Cx,
        tag: &str,
        value: &Value,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if self.approval.as_deref() == Some(tag) && !self.pending {
            if value == true {
                self.approval = None;
                self.send(ops, "confirm", json!({"token":tag}));
            } else {
                self.cancel(ops);
            }
        }
        SheetFlow::Stay
    }
    fn closed(&mut self, _cx: &mut Cx, ops: &mut SheetOps) {
        self.cancel(ops);
    }
    fn on_response(
        &mut self,
        cx: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if tag == "cancel" || !self.pending || self.intent["action"] != tag {
            return SheetFlow::Stay;
        }
        self.pending = false;
        let cancelled = std::mem::take(&mut self.cancelling);
        let data = match desk::result(ops, &self.target, result) {
            Ok(data)
                if self.owns(ops, &data["projectId"])
                    && (tag == "list" || self.data["projectId"] == data["projectId"]) =>
            {
                data
            }
            Ok(_) => {
                self.error = Some(tr("work.unavailable"));
                return SheetFlow::Stay;
            }
            Err(err) => {
                let mut message = if err.starts_with("devices.")
                    && err.len() < 48
                    && err[8..].bytes().all(|c| c.is_ascii_alphabetic())
                {
                    tr(&err)
                } else {
                    plain(&err)
                };
                if tag == "confirm" {
                    message.push_str(&format!("\n{}", label("uncertain")));
                    self.build = Value::Null;
                    self.device = Value::Null;
                    self.data = Value::Null;
                    self.page = Page::List;
                }
                self.error = Some(message);
                return SheetFlow::Stay;
            }
        };
        match tag {
            "list" => {
                self.data = data.clone();
                self.device = Value::Null;
                self.build = Value::Null;
                self.page = Page::List;
                self.screenshot.set_text(cx, "");
            }
            "inspect"
                if data["build"]["path"] == self.intent["path"]
                    && data["build"]["package"] == "sh.paseo.sessions"
                    && data["build"]["sha256"].is_string() =>
            {
                self.build = data["build"].clone();
                self.page = Page::Lab;
            }
            "preview" if !cancelled => return self.confirm(ops, data),
            "preview" => self.error = Some(label("cancelled")),
            "confirm" | "manual" | "check"
                if same_build(&data["entries"][0], &self.device, &self.build) =>
            {
                self.data["revision"] = data["revision"].clone();
                self.data["entries"] = data["entries"].clone();
                let entry = &data["entries"][0];
                let status = j::text(entry, "status");
                self.page = Page::Lab;
                if status == "unknown" {
                    self.error = Some(label("uncertain"));
                } else if tag == "check" && status != "pass" {
                    self.error = Some(label("mismatch"));
                } else if entry["image"].is_object() {
                    self.screenshot.set_text(cx, "");
                    self.page = Page::Entry(0, 0);
                } else {
                    ops.toast(
                        format!("{} · {}", label(j::text(entry, "kind")), label(status)),
                        status == "fail",
                    );
                }
            }
            _ => self.error = Some(label("changed")),
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn qa_history_follows_a_physical_device_and_digest_not_a_path_or_transport() {
        let entry = json!({"device":{"platform":"android","id":"p","transport":1},"build":{"path":"same.apk","sha256":"a"}});
        let device = json!({"platform":"android","id":"p","transport":2});
        assert!(same_build(&entry, &device, &entry["build"]));
        assert!(!same_build(
            &entry,
            &device,
            &json!({"path":"same.apk","sha256":"b"})
        ));
        assert!(!same_build(
            &entry,
            &json!({"platform":"ios","id":"p"}),
            &entry["build"]
        ));
    }
    #[test]
    fn a_preview_cannot_switch_action_device_or_evidence_source() {
        let intent = json!({"kind":"import","device":{"id":"a"},"build":{"sha256":"b"},"revision":"c","source":"screen.png"});
        let mut data = json!({"token":"t","plan":intent});
        data["plan"]["image"] = json!({"sha256":"s"});
        assert!(matches_preview(&intent, &data));
        for key in ["kind", "device", "build", "source", "revision"] {
            let mut changed = data.clone();
            changed["plan"][key] = json!("install");
            assert!(!matches_preview(&intent, &changed));
        }
    }
}
