//! One bounded, read-only neighborhood at a time. Moving around a graph never
//! issues a new request; opening a source checks its identity again on the host.
use super::{
    Field, FieldEvent, Sheet, SheetFlow, SheetOps, apply_ops, desk, inbox, workflows::Body,
};
use crate::common::{
    PanelTarget, TabPlacement, UiContext, UiEffect, json as j, paint::rect, tr, tr_args,
};
use crate::shell::{PaseoShell, commands, ui::Ui};
use makepad_widgets::*;
use paseo_gui_core::CoreError;
use serde_json::{Value, json};

const PAGE: usize = 7;
const GROUPS: [&str; 4] = ["hits", "sessions", "notes", "files"];

fn label(key: &str) -> String {
    tr(&format!("knowledge.{key}"))
}

pub(super) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(owner) = desk::binding::Session::new(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Knowledge {
        owner,
        location: desk::location(ui, &target),
        target,
        query: Field::new("", &label("example")).autofocus(),
        submitted: false,
        pending: None,
        error: None,
        graph: Graph::default(),
        group: 0,
        offset: 0,
        trail: vec![],
        context: None,
        search: Value::Null,
    };
    let mut ops = SheetOps::new(ui);
    sheet.search(&mut ops, json!({"query":""}));
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy)]
struct Link {
    id: usize,
    relation: Option<&'static str>,
    line: Option<u64>,
}

impl Link {
    fn root(id: usize) -> Self {
        Self {
            id,
            relation: None,
            line: None,
        }
    }
}

#[derive(Default)]
struct Graph {
    data: Value,
    groups: [Vec<Link>; 4],
    adjacent: Vec<Vec<Link>>,
}

fn index(value: &Value, len: usize) -> Option<usize> {
    usize::try_from(value.as_u64()?).ok().filter(|i| *i < len)
}

impl Graph {
    fn from_data(data: &Value) -> Self {
        let nodes = j::array(data, "nodes");
        let mut groups: [Vec<Link>; 4] = Default::default();
        groups[0].extend(
            j::array(data, "hits")
                .iter()
                .filter_map(|id| index(id, nodes.len()).map(Link::root)),
        );
        for (i, node) in nodes.iter().enumerate() {
            match j::text(node, "kind") {
                "session" => groups[1].push(Link::root(i)),
                "note" | "decision" => groups[2].push(Link::root(i)),
                "file" => groups[3].push(Link::root(i)),
                _ => {}
            }
        }
        let mut adjacent = vec![vec![]; nodes.len()];
        for edge in j::array(data, "edges") {
            let (Some(from), Some(to)) =
                (index(&edge[0], nodes.len()), index(&edge[1], nodes.len()))
            else {
                continue;
            };
            let (outgoing, incoming) = match edge[2].as_str() {
                Some("edit") => ("edited", "editedBy"),
                Some("mention") => ("mentions", "mentionedBy"),
                Some("approved") => ("approved", "source"),
                Some("message") => ("message", "source"),
                _ => continue,
            };
            let line = edge[3].as_u64();
            adjacent[from].push(Link {
                id: to,
                relation: Some(outgoing),
                line,
            });
            adjacent[to].push(Link {
                id: from,
                relation: Some(incoming),
                line,
            });
        }
        for links in &mut adjacent {
            links.sort_by_key(|link| match link.relation {
                Some("source") => 0,
                Some("approved" | "mentions") => 1,
                Some("edited" | "editedBy") => 2,
                _ => 3,
            });
        }
        Self {
            data: data.clone(),
            groups,
            adjacent,
        }
    }

    fn node(&self, id: usize) -> &Value {
        &self.data["nodes"][id]
    }

    fn source(&self, id: usize) -> Option<&Value> {
        let node = self.node(id);
        let source = if node["kind"] == "session" {
            node
        } else {
            self.node(index(&node["source"], self.adjacent.len())?)
        };
        (source["kind"] == "session").then_some(source)
    }

    fn line(&self, link: Link) -> Option<u64> {
        if link.relation.is_some() {
            link.line
        } else {
            self.node(link.id)["line"].as_u64()
        }
    }
    fn title(&self, link: Link) -> String {
        let node = self.node(link.id);
        let mut summary = match j::text(node, "kind") {
            key @ ("session" | "user" | "assistant" | "file" | "note" | "decision") => label(key),
            _ => label("hits"),
        };
        if let Some(relation) = link.relation {
            summary = format!("{} · {summary}", label(relation));
        }
        if let Some(seq) = node["cursor"]["seq"].as_i64() {
            summary.push_str(&format!(" #{seq}"));
        }
        if node["kind"] == "file" {
            if let Some(line) = self.line(link) {
                summary.push_str(&format!(" · L{line}"));
            }
        } else if let Some(source) = self.source(link.id) {
            let tag = if node["kind"] == "session" || j::text(source, "text").is_empty() {
                j::text(&source["anchor"], "provider")
            } else {
                j::text(source, "text")
            };
            if !tag.is_empty() {
                summary.push_str(" · ");
                summary.push_str(tag);
            }
        }
        summary
    }

    fn detail(&self, id: usize) -> &str {
        let node = self.node(id);
        let text = j::text(node, "text");
        if text.is_empty() && node["kind"] == "session" {
            j::text(&node["anchor"], "id")
        } else {
            text
        }
    }
}

struct Knowledge {
    target: PanelTarget,
    owner: desk::binding::Session,
    location: String,
    query: Field,
    submitted: bool,
    pending: Option<&'static str>,
    error: Option<String>,
    graph: Graph,
    group: usize,
    offset: usize,
    trail: Vec<(Link, usize)>,
    context: Option<Value>,
    search: Value,
}

fn pair(body: &mut Body, actions: [(&str, &str, &str); 2]) {
    body.y += desk::pair(
        body.ui,
        body.cx,
        rect(body.x, body.y, body.w, 0.0),
        body.interactive,
        actions,
    );
}

impl Knowledge {
    fn send(&mut self, ops: &mut SheetOps, action: &'static str, mut input: Value) {
        input["action"] = json!(action);
        if self.owner.live(&ops.state, &self.target).is_some()
            && desk::request(ops, &self.target, "knowledge", input, action)
        {
            self.pending = Some(action);
            self.error = None;
        } else {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn search(&mut self, ops: &mut SheetOps, scope: Value) {
        let query = self.query.text();
        if query.trim().len() > 512 {
            self.error = Some(label("length"));
            return;
        }
        self.search = scope;
        self.search["query"] = json!(query.trim());
        self.send(ops, "search", self.search.clone());
    }

    fn selected(&self) -> Option<Link> {
        self.trail.last().map(|(link, _)| *link)
    }

    fn links(&self) -> &[Link] {
        match self.selected() {
            Some(link) => &self.graph.adjacent[link.id],
            None => &self.graph.groups[self.group],
        }
    }

    fn draw_results(&self, body: &mut Body) {
        let links = self.links();
        if links.is_empty() {
            body.note(
                &label(if self.trail.is_empty() {
                    "empty"
                } else {
                    "isolated"
                }),
                false,
            );
            return;
        }
        let end = (self.offset + PAGE).min(links.len());
        body.note(
            &format!(
                "{}  {}–{} / {}",
                label(if self.trail.is_empty() {
                    GROUPS[self.group]
                } else {
                    "neighbors"
                }),
                self.offset + 1,
                end,
                links.len()
            ),
            false,
        );
        let rows = desk::ListRows::new(body.ui, body.cx);
        for (i, &link) in links.iter().enumerate().take(end).skip(self.offset) {
            let icon = match j::text(self.graph.node(link.id), "kind") {
                "session" => "message-square",
                "file" => "file-text",
                "note" | "decision" => "bookmark",
                _ => "chevron-right",
            };
            let id = format!("node:{i}");
            rows.draw(
                body.ui,
                body.cx,
                rect(body.x, body.y, body.w, rows.height),
                body.interactive.then_some(id.as_str()),
                Some(icon),
                &self.graph.title(link),
                self.graph.detail(link.id),
            );
            body.y += rows.height;
        }
        if self.offset > 0 {
            body.action("previous", "chevron-left", &label("previous"));
        }
        if end < links.len() {
            body.action("next", "chevron-right", &label("next"));
        }
    }

    fn draw_graph(&self, body: &mut Body, link: Link) {
        let node = self.graph.node(link.id);
        body.note(&self.graph.title(link), false);
        body.note(self.graph.detail(link.id), false);
        let date = j::text(node, "date");
        if !date.is_empty() {
            body.note(date, false);
        }
        if node["scope"] == "project" {
            body.note(&label("projectNote"), false);
        }
        if node["scope"] == "session" {
            body.note(&label("sessionNote"), false);
        }
        if !j::array(node, "terms").is_empty() {
            let terms = j::array(node, "terms")
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" · ");
            body.note(
                &format!(
                    "{}: {terms}",
                    label(if node["related"] == true {
                        "related"
                    } else {
                        "terms"
                    })
                ),
                false,
            );
        }
        if let Some(source) = self.graph.source(link.id) {
            let anchor = &source["anchor"];
            if node["kind"] == "file" {
                body.note(j::text(anchor, "root"), false);
                body.action("locate", "file-text", &label("openFile"));
            } else {
                if node["kind"] == "session" {
                    body.note(j::text(anchor, "cwd"), false);
                    if !node["older"].is_null() {
                        body.action("older", "chevron-left", &label("older"));
                    }
                    body.action("focus", "search", &label("focus"));
                }
                if !node["cursor"].is_null() {
                    body.action("context", "message-square", &label("context"));
                }
                body.action("locate", "arrow-up-right", &label("openSession"));
            }
        }
        body.divider();
        self.draw_results(body);
        if self.trail.len() > 1 {
            body.action("root", "chevron-left", &label("back"));
        }
    }

    fn draw_home(&mut self, body: &mut Body, scope: &mut Scope) {
        body.note(&self.location, false);
        body.field(scope, &mut self.query, &label("intro"), false);
        pair(
            body,
            [
                ("submit", "search", &label("search")),
                ("clear", "refresh-cw", &label("clear")),
            ],
        );
        let data = &self.graph.data;
        if data.is_null() {
            return;
        }
        if !self.search["anchor"].is_null() {
            if let Some(link) = self.graph.groups[1].first() {
                body.note(
                    &format!("{} · {}", label("focused"), self.graph.detail(link.id)),
                    false,
                );
                if !self.graph.node(link.id)["older"].is_null() {
                    body.action("earlier", "chevron-left", &label("older"));
                }
            }
            body.action("project", "chevron-left", &label("project"));
        }
        body.note(
            &tr_args(
                "knowledge.coverage",
                &[
                    ("count", &data["count"].to_string()),
                    ("total", &data["sessionTotal"].to_string()),
                    ("hits", &data["total"].to_string()),
                ],
            ),
            false,
        );
        if data["partial"] == true {
            body.note(&label("partial"), false);
        }
        if j::int(data, "total", 0) > self.graph.groups[0].len() as i64 {
            body.note(&label("limit"), false);
        }
        pair(
            body,
            [
                ("hits", "search", &label("hits")),
                ("sessions", "message-square", &label("sessions")),
            ],
        );
        pair(
            body,
            [
                ("notes", "bookmark", &label("notes")),
                ("files", "file-text", &label("files")),
            ],
        );
        self.draw_results(body);
        body.divider();
        if !data["previous"].is_null() {
            body.action("newerBatch", "chevron-left", &label("newerBatch"));
        }
        if !data["next"].is_null() {
            body.action("olderBatch", "chevron-right", &label("olderBatch"));
        }
        pair(
            body,
            [
                ("memory", "bookmark", &tr("desk.memory")),
                ("attribution", "file-text", &tr("desk.attribution")),
            ],
        );
    }

    fn open_source(&self, ops: &mut SheetOps, result: &Value) -> bool {
        let Some(link) = self.selected() else {
            return false;
        };
        let Some(source) = self.graph.source(link.id) else {
            return false;
        };
        let anchor = &source["anchor"];
        let Some((host, _)) = self.owner.live(&ops.state, &self.target) else {
            return false;
        };
        let Some(workspace) = host.workspace(j::text(anchor, "workspaceId")) else {
            return false;
        };
        if result["id"] != anchor["id"]
            || result["workspaceId"] != anchor["workspaceId"]
            || anchor["projectId"] != self.owner.project
            || workspace["projectId"] != anchor["projectId"]
            || workspace["workspaceDirectory"] != anchor["root"]
            || !workspace["archivedAt"].is_null()
            || !workspace["archivingAt"].is_null()
            || host.agent(j::text(anchor, "id")).is_some_and(|agent| {
                agent["internal"] == true
                    || !agent["archivedAt"].is_null()
                    || ["workspaceId", "provider", "createdAt", "cwd"]
                        .iter()
                        .any(|&key| agent[key] != anchor[key])
            })
        {
            return false;
        }
        let host_id = self.target.server_id.clone();
        if self.graph.node(link.id)["kind"] == "file" {
            let path = j::text(result, "path");
            if path != self.graph.detail(link.id) || !safe_file(path) {
                return false;
            }
            let path = if let Some(line) = result["line"].as_u64() {
                format!("{path}#L{line}")
            } else {
                path.to_owned()
            };
            inbox::open_destination(
                ops,
                UiEffect::OpenFile {
                    host_id,
                    workspace_id: j::text(result, "workspaceId").into(),
                    path,
                },
            );
        } else {
            let id = j::text(result, "id").to_owned();
            ops.run(move |shell, cx, ui| {
                if shell.data.page.is_some() {
                    commands::close_page(shell, cx);
                }
                commands::open_agent(shell, ui, &host_id, &id, None, TabPlacement::Main);
            });
        }
        true
    }
}

fn safe_file(path: &str) -> bool {
    !path.contains(['\\', ':', '#', '?', '%'])
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|s| !s.is_empty() && !s.starts_with('.') && s != "~" && s.trim() == s)
}

impl Sheet for Knowledge {
    fn title(&self) -> String {
        if self.context.is_some() {
            label("context")
        } else if self.selected().is_some() {
            label("graph")
        } else {
            tr("desk.knowledge")
        }
    }
    fn can_go_back(&self) -> bool {
        self.pending.is_none() && !self.trail.is_empty()
    }
    fn sync(&mut self, _shell: &PaseoShell, state: &paseo_gui_core::CoreState) {
        if !self.graph.data.is_null() && inbox::session_owner(state, &self.target).is_none() {
            self.graph = Graph::default();
            self.trail.clear();
            self.context = None;
            self.search = Value::Null;
            self.error = Some(tr("work.unavailable"));
        }
    }
    fn max_width(&self) -> f64 {
        600.0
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
            interactive,
        };
        if let Some(error) = &self.error {
            body.note(error, true);
        }
        if self.pending.is_some() {
            body.note(&label("pending"), false);
        } else if let Some(context) = &self.context {
            for row in j::array(context, "rows") {
                let who = label(if row["kind"] == "user" {
                    "user"
                } else {
                    "assistant"
                });
                let marker = if row["selected"] == true {
                    label("selected")
                } else {
                    String::new()
                };
                body.note(&format!("{who} #{}  {marker}", row["seq"]), false);
                body.note(j::text(row, "text"), false);
                if row["truncated"] == true {
                    body.note("…", false);
                }
                body.divider();
            }
            body.action("locate", "arrow-up-right", &label("openSession"));
        } else if let Some(link) = self.selected() {
            self.draw_graph(&mut body, link);
        } else {
            self.draw_home(&mut body, scope);
        }
        body.y - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending.is_some() {
            return SheetFlow::Stay;
        }
        if self.owner.live(&ops.state, &self.target).is_none() {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Close;
        }
        self.error = None;
        if let Some(i) = id
            .strip_prefix("node:")
            .and_then(|n| n.parse::<usize>().ok())
            && let Some(&link) = self.links().get(i)
        {
            if self.trail.len() == 48 {
                self.trail.remove(1);
            }
            self.trail.push((link, self.offset));
            self.offset = 0;
        } else if let Some(i) = GROUPS.iter().position(|group| *group == id) {
            self.group = i;
            self.offset = 0;
        } else {
            match id {
                "sheet:back" => {
                    if self.context.take().is_none()
                        && let Some((_, previous)) = self.trail.pop()
                    {
                        self.offset = previous;
                    }
                }
                "root" => {
                    self.trail.clear();
                    self.offset = 0;
                }
                "next" if self.offset + PAGE < self.links().len() => self.offset += PAGE,
                "previous" => self.offset = self.offset.saturating_sub(PAGE),
                "clear" => {
                    self.query.set_text(cx, "");
                    self.search(ops, json!({}));
                }
                "submit" => self.search(ops, self.search.clone()),
                "project" => self.search(ops, json!({})),
                "earlier" => {
                    if let Some(link) = self.graph.groups[1].first() {
                        let source = self.graph.node(link.id);
                        self.search(
                            ops,
                            json!({"anchor":source["anchor"],"cursor":source["older"]}),
                        );
                    }
                }
                "newerBatch" | "olderBatch" => {
                    let key = if id == "newerBatch" {
                        "previous"
                    } else {
                        "next"
                    };
                    self.search(ops, json!({"offset":self.graph.data[key]}));
                }
                "focus" | "older" | "context" | "locate" => {
                    let Some(link) = self.selected() else {
                        return SheetFlow::Stay;
                    };
                    let Some(source) = self.graph.source(link.id) else {
                        return SheetFlow::Stay;
                    };
                    let node = self.graph.node(link.id);
                    let mut input = json!({"anchor":source["anchor"]});
                    match id {
                        "focus" => self.search(ops, input),
                        "older" => {
                            input["cursor"] = source["older"].clone();
                            self.search(ops, input);
                        }
                        "context" => {
                            input["cursor"] = node["cursor"].clone();
                            self.send(ops, "context", input);
                        }
                        _ => {
                            if node["kind"] == "file" {
                                input["path"] = node["text"].clone();
                                input["line"] = json!(self.graph.line(link));
                            }
                            self.send(ops, "locate", input);
                        }
                    }
                }
                "memory" => desk::launch(ops, self.target.clone(), "memory"),
                "attribution" => desk::launch(ops, self.target.clone(), "attribution"),
                _ => {}
            }
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.pending.is_none()
            && self.trail.is_empty()
            && matches!(
                self.query.handle_event(cx, event, scope),
                Some(FieldEvent::Returned(_))
            )
        {
            self.submitted = true;
        }
        SheetFlow::Stay
    }

    fn after_event(&mut self, cx: &mut Cx, ops: &mut SheetOps) -> SheetFlow {
        if std::mem::take(&mut self.submitted) {
            return self.click(cx, "submit", ops);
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
        if self.pending != Some(tag) {
            return SheetFlow::Stay;
        }
        self.pending = None;
        if self.owner.live(&ops.state, &self.target).is_none() {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Close;
        }
        match desk::result(ops, &self.target, result) {
            Err(error) => {
                if tag == "search" {
                    self.graph = Graph::default();
                    self.trail.clear();
                    self.context = None;
                    self.search = Value::Null;
                }
                self.error = Some(error);
            }
            Ok(data) => match tag {
                "search" => {
                    self.graph = Graph::from_data(data);
                    self.group = 0;
                    self.offset = 0;
                    self.trail.clear();
                    self.context = None;
                }
                "context" => self.context = Some(data.clone()),
                "locate" if self.open_source(ops, data) => return SheetFlow::Close,
                _ => self.error = Some(tr("work.unavailable")),
            },
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacency_retains_each_mentions_own_line_and_filters_invalid_ids() {
        let graph = Graph::from_data(
            &json!({"nodes":[{"kind":"session"},{"kind":"file","source":0},{"kind":"user","source":0}],
            "edges":[[0,1,"edit",7],[2,1,"mention",40],[1,300,"edit",1],[1,2,"unknown",4]],"hits":[1,400]}),
        );
        assert_eq!(graph.groups[0].len(), 1);
        assert_eq!(graph.adjacent[1].len(), 2);
        assert_eq!(graph.adjacent[0][0].line, Some(7));
        assert_eq!(graph.adjacent[2][0].line, Some(40));
        assert_eq!(graph.adjacent[1][0].relation, Some("editedBy"));
    }

    #[test]
    fn host_text_cannot_inject_a_navigation_target() {
        for path in [
            "../secret.rs",
            "src/a.rs#L10",
            "C:\\outside.rs",
            "/etc/config",
            "file://other",
            "a/%2e%2e/file.rs",
        ] {
            assert!(!safe_file(path));
        }
        assert!(safe_file("src/로그인.rs"));
    }
}
