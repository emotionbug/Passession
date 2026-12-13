//! A live, session-bound tree and a separately addressed, tool-free question.
use super::{
    ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, apply_ops, desk, inbox, workflows::Body,
};
use crate::common::{
    PanelTarget, TabPlacement, UiContext, UiEffect, json as j, paint::rect, tr, tr_args,
};
use crate::shell::{PaseoShell, ui::Ui};
use makepad_widgets::*;
use paseo_gui_core::CoreError;
use serde_json::{Value, json};
use std::collections::HashMap;

fn label(key: &str) -> String {
    tr(&format!("constellation.{key}"))
}
fn status(value: &Value) -> String {
    label(match value["status"].as_str() {
        Some("running" | "initializing") => "running",
        Some("idle") => "idle",
        Some("completed") => "completed",
        Some("failed" | "error") => "failed",
        Some("canceled" | "cancelled") => "canceled",
        Some("closed") => "closed",
        Some("stopping") => "stopping",
        Some("unsupported") => "unsupported",
        _ => "unknown",
    })
}
fn plain(s: &str) -> String {
    s.chars().map(|c|if c.is_control() || matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}') {' '} else {c}).collect()
}

pub(super) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let mut ops = SheetOps::new(ui);
    let mut sheet = Constellation {
        location: desk::location(ui, &target),
        target,
        data: Value::Null,
        tree: vec![],
        selected: None,
        asking: false,
        question: Field::new("", &label("placeholder")).multiline(),
        preview: Value::Null,
        expanded: false,
        confirmation: None,
        poll: None,
        refresh: false,
        generation: 0,
        snapshot: 0,
        pending: false,
        error: None,
    };
    sheet.request(cx, &mut ops, json!({"action":"get"}), false);
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

struct Constellation {
    location: String,
    target: PanelTarget,
    data: Value,
    tree: Vec<Branch>,
    selected: Option<usize>,
    asking: bool,
    question: Field,
    preview: Value,
    expanded: bool,
    confirmation: Option<Value>,
    poll: Option<Timer>,
    refresh: bool,
    generation: u64,
    snapshot: u64,
    pending: bool,
    error: Option<String>,
}

#[derive(Debug, PartialEq)]
struct Branch {
    index: usize,
    depth: usize,
    parent: Option<usize>,
}
fn key(row: &Value) -> (&str, &str, &str) {
    (
        j::text(row, "kind"),
        j::text(row, "owner"),
        j::text(row, "id"),
    )
}

// Link by provider-child + owning session, never by display name. Keep a
// disconnected descriptor visible even when its parent was not retained.
fn branches(rows: &[Value]) -> Vec<Branch> {
    let mut sessions = HashMap::new();
    let mut native = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        let (kind, owner, id) = key(row);
        if kind == "native" {
            native.insert((owner, id), i);
        } else if kind != "job" {
            sessions.insert(id, i);
        }
    }
    let mut roots = Vec::new();
    let mut children = vec![vec![]; rows.len()];
    for (i, row) in rows.iter().enumerate() {
        let (_, owner, _) = key(row);
        let parent = native
            .get(&(owner, j::text(row, "parent")))
            .or_else(|| sessions.get(owner));
        if let Some(&parent) = parent {
            children[parent].push(i);
        } else {
            roots.push(i);
        }
    }
    let mut result = Vec::with_capacity(rows.len());
    let mut seen = vec![false; rows.len()];
    let mut stack = vec![];
    for root in roots.into_iter().chain(0..rows.len()) {
        if seen[root] {
            continue;
        }
        stack.push((root, 0, None));
        while let Some((index, depth, parent)) = stack.pop() {
            if std::mem::replace(&mut seen[index], true) {
                continue;
            }
            result.push(Branch {
                index,
                depth,
                parent,
            });
            stack.extend(
                children[index]
                    .iter()
                    .rev()
                    .map(|&child| (child, depth + 1, Some(index))),
            );
        }
    }
    result
}
fn stop_action(node: &Value) -> Option<&'static str> {
    node["stop"].as_str().filter(|v| !v.is_empty())?;
    match j::text(node, "kind") {
        "job" => Some("stopJob"),
        "native" => Some("stopNative"),
        "worker" => Some("stopWorker"),
        _ => None,
    }
}
fn icon(row: &Value) -> &'static str {
    match j::text(row, "kind") {
        "job" => "activity",
        "native" => "bot",
        "worker" => "users",
        "parent" => "git-branch",
        _ => "message-square",
    }
}
fn summary(row: &Value) -> String {
    let mut detail = label(j::text(row, "kind"));
    for k in ["op", "role", "detail", "model", "provider"] {
        let s = j::text(row, k);
        if !s.is_empty() {
            detail.push_str(" · ");
            if k == "op" {
                detail.push_str(&label(s));
            } else {
                detail.push_str(&plain(s));
            }
            if k == "model" {
                break;
            }
        }
    }
    detail
}

fn context(b: &mut Body<'_, '_, '_, '_>, data: &Value) {
    let u = &data["usage"];
    if let Some((used, limit)) = u["used"]
        .as_u64()
        .zip(u["max"].as_u64())
        .filter(|&(_, n)| n > 0)
    {
        let share = used as f64 / limit as f64;
        b.note(
            &tr_args(
                "constellation.window",
                &[
                    ("used", &used.to_string()),
                    ("max", &limit.to_string()),
                    ("left", &u["remaining"].to_string()),
                ],
            ),
            false,
        );
        let width = (b.w - 24.).max(1.);
        let track = rect(b.x + 12., b.y, width, 6.);
        b.ui.fill(b.cx, track, b.ui.p.surface3, 3.);
        if used > 0 {
            let color = if share >= 0.9 {
                b.ui.p.danger
            } else {
                b.ui.p.accent
            };
            b.ui.fill(
                b.cx,
                rect(b.x + 12., b.y, width * share.min(1.), 6.),
                color,
                3.,
            );
        }
        b.y += 9.;
        let soon = share >= 0.85
            || u["turns"].as_u64().is_some_and(|n| n <= 2)
            || u["minutes"].as_u64().is_some_and(|n| n <= 5);
        if used >= limit {
            b.note(&label("full"), true);
        } else if let Some(minutes) = u["minutes"].as_u64() {
            b.note(
                &tr_args(
                    "constellation.minutes",
                    &[
                        ("n", &minutes.to_string()),
                        ("rate", &u["perMinute"].to_string()),
                    ],
                ),
                false,
            );
        } else if let Some(turns) = u["turns"].as_u64() {
            b.note(
                &tr_args(
                    "constellation.turns",
                    &[
                        ("n", &turns.to_string()),
                        ("rate", &u["perTurn"].to_string()),
                    ],
                ),
                false,
            );
        } else {
            b.note(&label("noTrend"), false);
        }
        if soon {
            b.note(&label("soon"), false);
        }
    } else {
        b.note(&label("noUsage"), false);
    }
    if data["compact"].is_string() {
        b.action("compact", "layers", &label("compact"));
    } else if data["omp"] == true {
        b.note(&label("idleOnly"), false);
    }
    b.action("inspector", "activity", &tr("desk.inspector"));
}

impl Constellation {
    fn nodes(&self) -> &[Value] {
        j::array(&self.data, "nodes")
    }
    fn side_running(&self) -> bool {
        matches!(
            self.data["side"]["status"].as_str(),
            Some("running" | "stopping")
        )
    }
    fn stop_poll(&mut self, cx: &mut Cx) {
        if let Some(timer) = self.poll.take() {
            cx.stop_timer(timer);
        }
        self.refresh = false;
    }
    fn schedule(&mut self, cx: &mut Cx) {
        self.stop_poll(cx);
        if !self.asking || self.side_running() {
            let active =
                self.side_running() || self.nodes().iter().any(|n| n["status"] == "running");
            self.poll = Some(cx.start_timeout(if active { 2. } else { 5. }));
        }
    }
    fn request(&mut self, cx: &mut Cx, ops: &mut SheetOps, mut input: Value, background: bool) {
        self.stop_poll(cx);
        self.generation += 1;
        let tag = format!("{}:{}", j::text(&input, "action"), self.generation);
        if input["action"] != "get" {
            input["identity"] = self.data["identity"].clone();
        }
        if desk::request(ops, &self.target, "constellation", input, &tag) {
            self.pending = !background;
            self.error = None;
        } else {
            self.error = Some(tr("work.unavailable"));
        }
    }
    fn confirm(&mut self, cx: &mut Cx, ops: &SheetOps, input: Value, subject: &str) -> SheetFlow {
        self.stop_poll(cx);
        self.generation += 1;
        let action = j::text(&input, "action");
        let title = label(action);
        let body = label(&format!("{action}Info"));
        let message = format!("{}\n{}\n\n{body}", plain(&self.location), plain(subject));
        let destructive = action != "ask";
        self.confirmation = Some(input);
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &title,
            &message,
            &title,
            destructive,
            &self.generation.to_string(),
        )))
    }
    fn load(&mut self, data: &Value) {
        let rows = j::array(data, "nodes");
        self.selected = self
            .selected
            .and_then(|i| self.nodes().get(i))
            .and_then(|previous| rows.iter().position(|row| key(row) == key(previous)));
        self.tree = branches(rows);
        self.snapshot += 1;
        self.data = data.clone();
    }
    fn tree(&self, b: &mut Body<'_, '_, '_, '_>) {
        let list = desk::ListRows::new(b.ui, b.cx);
        let step = if b.w < 380. { 12. } else { 20. };
        for branch in &self.tree {
            let row = &self.nodes()[branch.index];
            let indent = (branch.depth as f64 * step).min(b.w * 0.3);
            let bounds = rect(b.x + indent, b.y, b.w - indent, list.height);
            if self.selected == Some(branch.index)
                || (self.selected.is_none() && row["kind"] == "source")
            {
                b.ui.fill(b.cx, bounds, b.ui.p.surface3, 6.);
            }
            if indent > 0. {
                let x = b.x + indent - step * 0.5;
                b.ui.fill(b.cx, rect(x, b.y, 1., list.height), b.ui.p.muted, 0.);
                b.ui.fill(
                    b.cx,
                    rect(x, b.y + list.height * 0.5, step * 0.5, 1.),
                    b.ui.p.muted,
                    0.,
                );
            }
            let id = format!("select:{}:{}", self.snapshot, branch.index);
            list.draw(
                b.ui,
                b.cx,
                bounds,
                b.interactive.then_some(id.as_str()),
                Some(icon(row)),
                &format!("{} · {}", status(row), plain(j::text(row, "title"))),
                &summary(row),
            );
            b.y += list.height;
        }
    }
    fn detail(&self, b: &mut Body<'_, '_, '_, '_>, index: usize) {
        let row = &self.nodes()[index];
        b.note(
            &format!("{} · {}", status(row), plain(j::text(row, "title"))),
            false,
        );
        b.note(&summary(row), false);
        b.note(&plain(j::text(row, "id")), false);
        if let Some(i) = self
            .tree
            .iter()
            .find(|branch| branch.index == index)
            .and_then(|branch| branch.parent)
        {
            b.action(
                "parent",
                "git-branch",
                &tr_args(
                    "constellation.link",
                    &[("title", &plain(j::text(&self.nodes()[i], "title")))],
                ),
            );
        }
        if let Some(call) = row["call"].as_str() {
            b.note(
                &tr_args("constellation.call", &[("id", &plain(call))]),
                false,
            );
        }
        b.action(
            "open",
            "arrow-right",
            &label(if row["kind"] == "job" {
                "openOwner"
            } else {
                "open"
            }),
        );
        if let Some(action) = stop_action(row) {
            b.action("stop", "square", &label(action));
        }
        if let Some(output) = row["output"].as_str() {
            b.divider();
            b.note(&label("output"), false);
            b.note(output, false);
        }
        b.action("sheet:back", "git-branch", &label("tree"));
    }
    fn dashboard(&self, b: &mut Body<'_, '_, '_, '_>) {
        let wide = !b.ui.compact && b.w >= 680.;
        if !wide && let Some(index) = self.selected {
            self.detail(b, index);
            return;
        }
        let side = if self.data["side"].is_null() {
            label("side")
        } else {
            format!("{} · {}", label("side"), status(&self.data["side"]))
        };
        if self.data["model"].is_string() || !self.data["side"].is_null() {
            b.y += desk::pair(
                b.ui,
                b.cx,
                rect(b.x, b.y, b.w, 0.),
                b.interactive,
                [
                    ("side", "message-square", &side),
                    ("handoff", "arrow-right", &label("handoff")),
                ],
            );
        } else {
            b.action("handoff", "arrow-right", &label("handoff"));
            b.note(&label("ompOnly"), false);
        }
        b.divider();
        let (x, y, w) = (b.x, b.y, b.w);
        if wide {
            b.x += w * 0.54 + 6.;
            b.w = w * 0.46 - 6.;
        }
        if let Some(index) = self.selected {
            self.detail(b, index);
        } else {
            context(b, &self.data);
        }
        let bottom = b.y;
        if wide {
            b.x = x;
            b.y = y;
            b.w = w * 0.54 - 6.;
        } else {
            b.divider();
        }
        b.note(&label("live"), false);
        if self.data["partial"] == true {
            b.note(&label("partial"), true);
        }
        self.tree(b);
        b.y = b.y.max(bottom);
    }
    fn question(&mut self, b: &mut Body<'_, '_, '_, '_>, scope: &mut Scope) {
        let run = &self.data["side"];
        if !run.is_null() && self.preview.is_null() {
            b.note(
                &format!("{} · {}", status(run), plain(j::text(run, "model"))),
                run["status"] == "failed" || run["status"] == "unsupported",
            );
            b.note(j::text(run, "question"), false);
            if run["status"] == "running" {
                b.action("cancelQuestion", "square", &label("cancelQuestion"));
            }
            if run["status"] == "failed" {
                b.note(&label("failure"), true);
            }
            if let Some(answer) = run["answer"].as_str() {
                b.divider();
                b.note(answer, false);
            }
            if run["truncated"] == true {
                b.note(&label("truncated"), false);
            }
        }
        if !self.side_running() && self.data["model"].is_string() {
            if self.preview.is_null() {
                b.action("preview", "refresh-cw", &label("newQuestion"));
            } else {
                b.note(&label("isolation"), false);
                b.field(scope, &mut self.question, &label("prompt"), true);
                let rows = j::array(&self.preview, "rows");
                b.note(
                    &tr_args(
                        "constellation.snapshot",
                        &[
                            ("model", j::text(&self.preview, "model")),
                            ("n", &rows.len().to_string()),
                        ],
                    ),
                    false,
                );
                if !rows.is_empty() {
                    b.action(
                        "excerpts",
                        "history",
                        &label(if self.expanded { "hide" } else { "show" }),
                    );
                }
                if self.expanded {
                    for row in rows {
                        b.note(
                            &format!("{} · {}", label(j::text(row, "role")), j::text(row, "text")),
                            false,
                        );
                    }
                }
                b.action("ask", "message-square", &label("ask"));
                b.action("preview", "refresh-cw", &label("refreshSnapshot"));
            }
        }
        b.action("return", "arrow-right", &label("return"));
    }
    fn destination(&self, ops: &SheetOps, index: usize) -> Option<PanelTarget> {
        let row = self.nodes().get(index)?;
        let (kind, owner, id) = key(row);
        let session = if matches!(kind, "job" | "native") {
            owner
        } else {
            id
        };
        let root = self
            .nodes()
            .iter()
            .find(|n| n["id"] == session && n["cwd"].is_string())?;
        let target = inbox::session(&ops.state, &self.target.server_id, session)?;
        if target.workspace_id != self.target.workspace_id || root["cwd"] != target.cwd {
            return None;
        }
        if kind != "native" {
            return Some(target);
        }
        Some(
            PanelTarget::new(
                "provider_subagent",
                &target.server_id,
                &target.workspace_id,
                &target.cwd,
            )
            .with_id(id.to_owned())
            .with_title(plain(j::text(row, "title")))
            .with_data(json!({"parentAgentId":owner})),
        )
    }
}

impl Sheet for Constellation {
    fn title(&self) -> String {
        if self.asking {
            label("side")
        } else {
            tr("desk.constellation")
        }
    }
    fn max_width(&self) -> f64 {
        920.
    }
    fn can_go_back(&self) -> bool {
        !self.pending && (self.asking || self.selected.is_some())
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
        let mut b = Body {
            cx,
            ui,
            x,
            y,
            w,
            interactive: interactive && !self.pending,
        };
        b.note(&plain(&self.location), false);
        if let Some(error) = &self.error {
            b.note(error, true);
        }
        if self.pending {
            b.note(&tr("work.loading"), false);
        }
        if !self.pending && (!self.asking || self.error.is_some()) {
            b.action("get", "refresh-cw", &tr("reviewCenter.refresh"));
        }
        if self.asking {
            self.question(&mut b, scope);
        } else if self.data.is_object() {
            self.dashboard(&mut b);
        }
        b.y - y
    }
    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending || self.confirmation.is_some() {
            return SheetFlow::Stay;
        }
        match id {
            "sheet:back" => {
                if self.asking {
                    self.asking = false;
                    self.preview = Value::Null;
                    self.request(cx, ops, json!({"action":"get"}), false);
                } else {
                    self.selected = None;
                }
            }
            "get" => {
                self.preview = Value::Null;
                self.request(cx, ops, json!({"action":"get"}), false);
            }
            "inspector" | "handoff" => {
                self.stop_poll(cx);
                desk::launch(
                    ops,
                    self.target.clone(),
                    if id == "handoff" {
                        "handoff"
                    } else {
                        "inspector"
                    },
                );
            }
            "parent" => {
                self.selected = self
                    .tree
                    .iter()
                    .find(|b| Some(b.index) == self.selected)
                    .and_then(|b| b.parent)
            }
            "open" | "return" => {
                let target = if id == "return" {
                    inbox::session_owner(&ops.state, &self.target).map(|_| self.target.clone())
                } else {
                    self.selected.and_then(|i| self.destination(ops, i))
                };
                if let Some(target) = target {
                    self.stop_poll(cx);
                    inbox::open_destination(
                        ops,
                        UiEffect::OpenTab {
                            target,
                            placement: TabPlacement::Main,
                        },
                    );
                    return SheetFlow::Close;
                }
                self.error = Some(tr("work.unavailable"));
            }
            "stop" => {
                if let Some(row) = self.selected.and_then(|i| self.nodes().get(i))
                    && let Some(action) = stop_action(row)
                {
                    let input = json!({"action":action,"id":row["id"],"revision":row["stop"]});
                    let subject = format!("{} · {}", j::text(row, "title"), j::text(row, "id"));
                    return self.confirm(cx, ops, input, &subject);
                }
            }
            "compact" if self.data["compact"].is_string() => {
                let input = json!({"action":"compact","revision":self.data["compact"]});
                let title = self
                    .target
                    .title
                    .clone()
                    .or_else(|| self.target.id.clone())
                    .unwrap_or_default();
                return self.confirm(cx, ops, input, &title);
            }
            "side" | "preview" => {
                self.asking = true;
                if id == "preview" || self.data["side"].is_null() {
                    self.expanded = false;
                    self.request(
                        cx,
                        ops,
                        json!({"action":"preview","runId":self.data["side"]["id"]}),
                        false,
                    );
                }
            }
            "excerpts" => self.expanded = !self.expanded,
            "ask" if self.preview["preview"].is_string() => {
                let q = self.question.text();
                if q.trim().is_empty() || q.len() > 2048 {
                    self.error = Some(label("invalid"));
                    return SheetFlow::Stay;
                }
                let input = json!({"action":"ask","question":q,"preview":self.preview["preview"],"runId":self.data["side"]["id"]});
                let subject = format!("{} · {}", j::text(&self.preview, "model"), q.trim());
                return self.confirm(cx, ops, input, &subject);
            }
            "cancelQuestion" if self.data["side"]["status"] == "running" => {
                let input = json!({"action":"cancelQuestion","runId":self.data["side"]["id"]});
                let question = j::text(&self.data["side"], "question").to_owned();
                return self.confirm(cx, ops, input, &question);
            }
            _ => {
                if let Some((snapshot, index)) =
                    id.strip_prefix("select:").and_then(|s| s.split_once(':'))
                    && snapshot.parse::<u64>().ok() == Some(self.snapshot)
                    && let Ok(i) = index.parse::<usize>()
                    && i < self.nodes().len()
                {
                    self.selected = Some(i);
                }
            }
        }
        SheetFlow::Stay
    }
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.poll.is_some_and(|t| t.is_event(event).is_some()) {
            self.refresh = true;
            self.poll = None;
        }
        if self.asking && !self.pending && self.preview.is_object() {
            self.question.handle_event(cx, event, scope);
        }
        SheetFlow::Stay
    }
    fn after_event(&mut self, cx: &mut Cx, ops: &mut SheetOps) -> SheetFlow {
        if std::mem::take(&mut self.refresh) && !self.pending && self.confirmation.is_none() {
            self.request(cx, ops, json!({"action":"get"}), true);
        }
        SheetFlow::Stay
    }
    fn on_deliver(
        &mut self,
        cx: &mut Cx,
        tag: &str,
        value: &Value,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if tag.parse::<u64>().ok() == Some(self.generation)
            && let Some(input) = self.confirmation.take()
        {
            if value == true {
                self.request(cx, ops, input, false);
            } else {
                self.schedule(cx);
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
        let Some((action, n)) = tag.split_once(':') else {
            return SheetFlow::Stay;
        };
        if n.parse::<u64>().ok() != Some(self.generation) {
            return SheetFlow::Stay;
        }
        self.pending = false;
        match desk::result(ops, &self.target, result) {
            Ok(data) => {
                match action {
                    "get" => self.load(data),
                    "preview" => {
                        self.preview = data.clone();
                        self.question.focus(cx);
                    }
                    "ask" | "cancelQuestion" => {
                        self.preview = Value::Null;
                        self.data["side"] = data["side"].clone();
                        if action == "ask" {
                            self.question.set_text(cx, "");
                        }
                    }
                    _ => {
                        ops.toast(
                            label(if action == "compact" {
                                "submitted"
                            } else {
                                "stopped"
                            }),
                            false,
                        );
                        self.request(cx, ops, json!({"action":"get"}), false);
                        return SheetFlow::Stay;
                    }
                }
                self.schedule(cx);
            }
            Err(message) => {
                self.error = Some(match message.as_str() {
                    "Side question changed. Refresh and review it again." => label("stale"),
                    "Too many active side questions" | "Too many side questions" => label("busy"),
                    "Enter a question of 1–2048 bytes" => label("invalid"),
                    "Side questions require a supported OMP command and an active model" => {
                        label("ompOnly")
                    }
                    _ => plain(&message),
                })
            }
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_native_ids_are_scoped_and_cycles_do_not_hide_rows() {
        let data = json!({"nodes":[
            {"kind":"source","id":"s"}, {"kind":"worker","id":"w","owner":"s"},
            {"kind":"native","owner":"s","id":"a"}, {"kind":"native","owner":"w","id":"a"},
            {"kind":"native","owner":"s","id":"b","parent":"a"},
            {"kind":"native","owner":"w","id":"loop","parent":"loop"}
        ]});
        let tree = branches(j::array(&data, "nodes"));
        assert_eq!(tree.len(), 6);
        assert_eq!(tree.iter().find(|n| n.index == 4).unwrap().parent, Some(2));
        assert_eq!(tree.iter().find(|n| n.index == 3).unwrap().parent, Some(1));
        assert_eq!(tree.iter().find(|n| n.index == 5).unwrap().parent, None);
    }
    #[test]
    fn parent_and_historical_jobs_have_no_stop_control() {
        assert_eq!(stop_action(&json!({"kind":"parent","stop":"x"})), None);
        assert_eq!(
            stop_action(&json!({"kind":"job","status":"completed"})),
            None
        );
        assert_eq!(
            stop_action(&json!({"kind":"job","stop":"token"})),
            Some("stopJob")
        );
    }
}
