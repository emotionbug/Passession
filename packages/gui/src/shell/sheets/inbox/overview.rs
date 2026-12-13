//! Project sessions share the inbox's status and host semantics. Git evidence is
//! scoped to the selected checkout, never inferred from another worktree.
use super::*;
use crate::features::git::{pull_request as pr, wire};
use crate::shell::response_message;
use crate::shell::sheets::{apply_ops, desk, review_center as review};
use std::collections::{HashMap, HashSet};

pub(in crate::shell::sheets) fn open(
    shell: &mut PaseoShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
    origin: desk::Origin,
) {
    show(shell, cx, ui, target, false, origin);
}

pub(crate) fn lineage(
    shell: &mut PaseoShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
) {
    show(shell, cx, ui, target, true, desk::Origin::Direct);
}

fn show(
    shell: &mut PaseoShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
    tree: bool,
    origin: desk::Origin,
) {
    let Some((host, _)) = session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let Some(project) = desk::project(host, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut page = Overview::new(target, project, tree, origin);
    let mut ops = SheetOps::new(ui);
    if tree {
        if host.supports("providerSubagents") {
            ops.request(&page.target.server_id,
                json!({"type":"agent.provider_subagents.list.request","parentAgentId":page.target.id}),
                "agent.provider_subagents.list.response", "children");
        }
    } else {
        page.git.load(&page.target, &mut ops);
    }
    let id = shell.data.overlays.open_sheet(Box::new(page));
    apply_ops(shell, cx, ui, ops, Some(id));
}

pub(super) fn workspace_ids<'a>(host: hosts::Host<'a>, project: &str) -> HashSet<&'a str> {
    host.workspaces()
        .iter()
        .filter(|w| w["projectId"] == project && w["archivedAt"].is_null())
        .filter_map(|w| w["id"].as_str())
        .collect()
}

/// Labels describe ancestry only. Never promote a fork or a portable handoff
/// into a lifecycle child: stopping the source must not stop an independent chat.
fn ancestor<'a>(agent: &'a Value, server: &str) -> Option<(&'a str, &'static str)> {
    let labels = &agent["labels"];
    for (value, name) in [
        (&labels["passession.fork-of"], "desk.fork"),
        (&labels["passession.handoff-from"], "desk.handoff"),
    ] {
        if let Some(id) = value.as_str().filter(|v| !v.is_empty()) {
            return Some((id, name));
        }
    }
    if labels["paseo.parent-server-id"]
        .as_str()
        .is_some_and(|s| !s.is_empty() && s != server)
    {
        return None;
    }
    [
        agent.get("parentAgentId"),
        labels.get("paseo.parent-agent-id"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|v| !v.is_empty())
    .map(|id| (id, "desk.child"))
}

/// Build only the connected component containing the selected session. Imported
/// labels can be stale or cyclic, and deep trees must not grow the call stack.
fn lineage_rows<'a>(
    agents: impl Iterator<Item = &'a Value>,
    server: &str,
    focus: &str,
    limit: usize,
) -> Vec<(&'a Value, usize, &'static str)> {
    let mut by_id = HashMap::new();
    let mut children = HashMap::<&str, Vec<&Value>>::new();
    for agent in agents {
        by_id.insert(j::text(agent, "id"), agent);
        if let Some((parent, _)) = ancestor(agent, server) {
            children.entry(parent).or_default().push(agent);
        }
    }
    let mut seen = HashSet::new();
    let mut root = focus;
    while let Some((parent, _)) = by_id.get(root).and_then(|a| ancestor(a, server)) {
        if !by_id.contains_key(parent) || !seen.insert(root) {
            break;
        }
        root = parent;
    }
    seen.clear();
    let mut stack = vec![(root, 0)];
    let mut result = Vec::new();
    while let Some((id, depth)) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(&agent) = by_id.get(id) else {
            continue;
        };
        let label = match ancestor(agent, server) {
            Some(_) if depth == 0 => "desk.detached",
            Some((_, kind)) => kind,
            None => "desk.root",
        };
        result.push((agent, depth, label));
        if result.len() == limit {
            break;
        }
        // Unrelated branches are not displayed; order only siblings we actually visit.
        if let Some(next) = children.get_mut(id) {
            next.sort_by_key(|&a| j::text(a, "createdAt"));
            stack.extend(
                next.iter()
                    .rev()
                    .map(|&child| (j::text(child, "id"), depth + 1)),
            );
        }
    }
    result
}

#[derive(Default)]
struct Checkout {
    branch: Option<String>,
    diff: Option<review::Evidence>,
    ci: Option<review::Evidence>,
    observation: Option<review::Observation>,
    loading: bool,
}

impl Checkout {
    fn load(&mut self, target: &PanelTarget, ops: &mut SheetOps) {
        *self = Self {
            loading: true,
            ..Self::default()
        };
        ops.request(
            &target.server_id,
            json!({"type":"checkout_status_request", "cwd":target.cwd}),
            "checkout_status_response",
            "branch",
        );
    }

    fn receive(
        &mut self,
        target: &PanelTarget,
        tag: &str,
        result: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) {
        let error =
            response_message(result).or_else(|| result.as_ref().ok().and_then(wire::payload_error));
        let failed = |summary| review::Evidence {
            summary,
            problems: true,
        };
        if tag == "diff" {
            self.observation = None;
        }
        if let Some(message) = error {
            match tag {
                "branch" => {
                    self.branch = Some(message);
                    self.loading = false;
                    return;
                }
                "pr" => self.ci = Some(failed(message)),
                "diff" => self.diff = Some(failed(message)),
                _ => return,
            }
        } else if let Ok(payload) = result {
            match tag {
                "branch" if payload["isGit"] == true => {
                    self.branch = Some(format!(
                        "{} · {}",
                        tr("reviewCenter.branch"),
                        j::text_or(payload, "currentBranch", "HEAD")
                    ));
                    let id = ops.core.observe(&target.server_id,
                        json!({"type":"subscribe_checkout_diff_request","cwd":target.cwd,
                        "compare":{"mode":"uncommitted","detail":"summary","ignoreWhitespace":false}}),
                        "subscribe_checkout_diff_response");
                    ops.track(id.clone(), "diff");
                    self.observation = Some(review::Observation(ops.core.clone(), id));
                    if payload["hasRemote"] == false {
                        self.ci = Some(review::Evidence {
                            summary: tr("reviewCenter.noRemote"),
                            problems: false,
                        });
                    } else {
                        ops.request(
                            &target.server_id,
                            json!({"type":"checkout_pr_status_request","cwd":target.cwd}),
                            "checkout_pr_status_response",
                            "pr",
                        );
                    }
                }
                "branch" => {
                    self.branch = Some(tr("reviewCenter.noGit"));
                    self.loading = false;
                    return;
                }
                "diff" => self.diff = Some(review::diff_evidence(payload)),
                "pr" => {
                    let status = &payload["status"];
                    self.ci = Some(if let Some(number) = pr::pull_request_number(status) {
                        let mut ci = review::ci_evidence(status);
                        ci.summary = format!("PR #{number} · {}", ci.summary);
                        ci
                    } else if payload["authState"] == "authenticated"
                        || payload["githubFeaturesEnabled"] == true
                    {
                        review::Evidence {
                            summary: tr("reviewCenter.noPr"),
                            problems: false,
                        }
                    } else {
                        failed(tr("reviewCenter.unknown"))
                    });
                }
                _ => return,
            }
        }
        self.loading = self.ci.is_none() || self.diff.is_none();
    }
}

struct Row {
    id: String,
    name: String,
    detail: String,
    depth: usize,
    needs_attention: bool,
}

impl Row {
    fn new(agent: &Value, focus: &str, bucket: StatusBucket, depth: usize, kind: &str) -> Self {
        let id = j::text(agent, "id");
        let mut detail = sidebar::agent_status_label(agent, bucket);
        if id == focus {
            detail.push_str(" · ");
            detail.push_str(&tr("desk.selected"));
        }
        if !kind.is_empty() {
            detail.push_str(" · ");
            detail.push_str(kind);
        }
        Self {
            id: id.to_owned(),
            name: title(agent),
            detail,
            depth,
            needs_attention: matches!(
                bucket,
                StatusBucket::NeedsInput | StatusBucket::Failed | StatusBucket::Attention
            ),
        }
    }
}
struct Overview {
    target: PanelTarget,
    project: String,
    origin: desk::Origin,
    tree: bool,
    has_desk: bool,
    limit: usize,
    has_more: bool,
    header: String,
    rows: Vec<Row>,
    revision: Option<(u64, u64, &'static str)>,
    available: bool,
    git: Checkout,
    children: Vec<PanelTarget>,
    child_error: Option<String>,
}

impl Overview {
    fn new(target: PanelTarget, project: &str, tree: bool, origin: desk::Origin) -> Self {
        Self {
            project: project.to_owned(),
            target,
            tree,
            origin,
            has_desk: false,
            limit: PAGE,
            has_more: false,
            header: String::new(),
            rows: Vec::new(),
            revision: None,
            available: true,
            git: Checkout::default(),
            children: Vec::new(),
            child_error: None,
        }
    }

    fn update(&mut self, host: hosts::Host<'_>) {
        let ids = workspace_ids(host, &self.project);
        let agents = host.agents().filter(|a| {
            !hosts::is_archived(a)
                && a["internal"] != true
                && !j::text(a, "id").is_empty()
                && ids.contains(j::text(a, "workspaceId"))
        });
        let name = host
            .projects()
            .iter()
            .find(|p| p["projectId"] == self.project)
            .map(|p| p.as_ref())
            .or_else(|| host.workspace(&self.target.workspace_id))
            .map(crate::features::workspace::host::project_name)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| crate::features::workspace::host::last_segment(&self.target.cwd));
        self.header = format!("{name} · {}\n{}", host.display_label(), self.target.cwd);
        let focus = self.target.id.as_deref().unwrap_or_default();
        self.rows.clear();
        if self.tree {
            let rows = lineage_rows(agents, &self.target.server_id, focus, self.limit + 1);
            self.has_more = rows.len() > self.limit;
            self.rows.extend(
                rows.into_iter()
                    .take(self.limit)
                    .map(|(agent, depth, relation)| {
                        Row::new(
                            agent,
                            focus,
                            work_bucket(agent, jobs(agent)),
                            depth,
                            &tr(relation),
                        )
                    }),
            );
            return;
        }
        let mut ranked = Vec::new();
        let mut running = 0;
        let mut waiting = 0;
        let mut failed = 0;
        let mut review = 0;
        let mut background = 0;
        let mut tokens = 0_u64;
        let mut cost = 0.0;
        let mut reports = 0;
        let mut costs = 0;
        for (index, agent) in agents.enumerate() {
            let jobs = jobs(agent);
            background += jobs.map_or(0, |j| j.0);
            let bucket = work_bucket(agent, jobs);
            let priority = STATUS_BUCKET_ORDER
                .iter()
                .position(|b| *b == bucket)
                .unwrap();
            let key = (
                priority,
                Reverse(sidebar::time_ms(agent, "updatedAt")),
                index,
            );
            ranked.push((key, agent, bucket));
            match bucket {
                StatusBucket::Running => running += 1,
                StatusBucket::NeedsInput => waiting += 1,
                StatusBucket::Failed => failed += 1,
                StatusBucket::Attention => review += 1,
                StatusBucket::Done => (),
            }
            let usage = &agent["lastUsage"];
            let input = usage["inputTokens"].as_u64();
            let output = usage["outputTokens"].as_u64();
            if input.is_some() || output.is_some() {
                reports += 1;
                tokens = tokens
                    .saturating_add(input.unwrap_or(0))
                    .saturating_add(output.unwrap_or(0));
            }
            if let Some(usd) = usage["totalCostUsd"].as_f64() {
                cost += usd;
                costs += 1;
            }
        }
        self.header.push_str(&format!(
            "\n{}\n{}",
            tr_args(
                "desk.counts",
                &[
                    ("all", &ranked.len().to_string()),
                    ("working", &running.to_string()),
                    ("waiting", &waiting.to_string()),
                    ("failed", &failed.to_string()),
                    ("review", &review.to_string()),
                    ("background", &background.to_string())
                ]
            ),
            tr_args(
                "desk.usage",
                &[
                    (
                        "tokens",
                        &if reports == 0 {
                            "—".into()
                        } else {
                            tokens.to_string()
                        }
                    ),
                    ("reports", &reports.to_string()),
                    (
                        "cost",
                        &if costs == 0 {
                            "—".into()
                        } else {
                            format!("${cost:.2}")
                        }
                    )
                ]
            )
        ));
        // Keep the full aggregate but only sort and format the requested page.
        // The source index preserves directory order when activity times tie.
        self.has_more = ranked.len() > self.limit;
        if self.has_more {
            ranked.select_nth_unstable_by_key(self.limit, |r| r.0);
            ranked.truncate(self.limit);
        }
        ranked.sort_unstable_by_key(|r| r.0);
        self.rows
            .extend(ranked.into_iter().map(|(_, agent, bucket)| {
                Row::new(agent, focus, bucket, 0, j::text(agent, "provider"))
            }));
    }
}

impl Sheet for Overview {
    fn title(&self) -> String {
        tr(if self.tree {
            "desk.lineage"
        } else {
            "desk.overview"
        })
    }
    fn max_width(&self) -> f64 {
        720.0
    }
    fn can_go_back(&self) -> bool {
        self.origin != desk::Origin::Direct
    }
    fn sync(&mut self, _: &PaseoShell, state: &CoreState) {
        let Some(host) = live_host(state, &self.target.server_id) else {
            self.available = false;
            self.revision = None;
            return;
        };
        self.has_desk = host.supports("agentDesk")
            && !self.target.workspace_id.is_empty()
            && !self.target.cwd.is_empty();
        let revision = directory_revision(host);
        if revision.is_some() && revision == self.revision {
            return;
        }
        self.revision = revision;
        self.available = desk::project(host, &self.target) == Some(self.project.as_str())
            && session_owner(state, &self.target).is_some();
        if self.available {
            self.update(host);
        }
    }
    fn draw(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        _: &mut Scope,
        x: f64,
        y: f64,
        w: f64,
        interactive: bool,
    ) -> f64 {
        if !self.available {
            return hint(ui, cx, x, y, w, &tr("work.unavailable"), true);
        }
        let mut top = y;
        if !self.tree && self.has_desk {
            top += desk::pair(
                ui,
                cx,
                rect(x, top, w, 0.0),
                interactive,
                [
                    ("missions", "columns-3", &tr("desk.missions")),
                    ("briefing", "history", &tr("desk.briefing")),
                ],
            );
        }
        top += hint(ui, cx, x, top, w, &self.header, false);
        if !self.tree {
            top += separator(ui, cx, x, top, w);
            if let Some(branch) = &self.git.branch {
                top += hint(ui, cx, x, top, w, branch, false);
            }
            for row in [&self.git.ci, &self.git.diff].into_iter().flatten() {
                let summary = row.summary.lines().next().unwrap_or_default();
                top += hint(ui, cx, x, top, w, summary, row.problems);
            }
            if self.git.loading {
                top += hint(ui, cx, x, top, w, &tr("work.loading"), false);
            } else {
                top += action(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    "refresh",
                    "refresh-cw",
                    &tr("reviewCenter.refresh"),
                );
            }
            let second = if self.has_desk {
                ("routing", "waypoints", tr("desk.routing"))
            } else {
                ("briefing", "history", tr("desk.briefing"))
            };
            top += desk::pair(
                ui,
                cx,
                rect(x, top, w, 0.0),
                interactive,
                [
                    ("review", "circle-check", &tr("work.review")),
                    (second.0, second.1, &second.2),
                ],
            );
        }
        top += separator(ui, cx, x, top, w);
        let list = desk::ListRows::new(ui, cx);
        for row in &self.rows {
            if ui.hits.clip_bounds(rect(x, top, w, list.height)).size.y <= 0.0 {
                top += list.height;
                continue;
            }
            let indent = (row.depth.min(8) as f64 * 14.0).min(w * 0.3);
            let icon = if row.needs_attention {
                "bell"
            } else if self.tree && row.depth > 0 {
                "git-branch"
            } else {
                "message-square"
            };
            let hit = format!("row:{}", row.id);
            list.draw(
                ui,
                cx,
                rect(x + indent, top, w - indent, list.height),
                interactive.then_some(hit.as_str()),
                Some(icon),
                &row.name,
                &row.detail,
            );
            top += list.height;
        }
        if self.has_more {
            top += action(ui, cx, x, top, w, "more", "chevron-down", &tr("work.more"));
        }
        if let Some(error) = &self.child_error {
            top += hint(ui, cx, x, top, w, error, true);
        }
        if !self.children.is_empty() {
            top += separator(ui, cx, x, top, w);
            top += hint(ui, cx, x, top, w, &tr("desk.native"), false);
            for child in &self.children {
                top += action(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    &format!("child:{}", child.key()),
                    "bot",
                    child.title.as_deref().unwrap_or_default(),
                );
            }
        }
        top - y
    }
    fn click(&mut self, _: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if id == "sheet:back" {
            return SheetFlow::Close;
        }
        if !self.available
            || session_owner(&ops.state, &self.target).is_none_or(|(host, _)| {
                desk::project(host, &self.target) != Some(self.project.as_str())
            })
        {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Close;
        }
        if let Some(agent) = id.strip_prefix("row:") {
            if self.rows.iter().any(|r| r.id == agent)
                && let Some(t) = session(&ops.state, &self.target.server_id, agent)
                && session_owner(&ops.state, &t)
                    .and_then(|(host, _)| host.workspace(&t.workspace_id))
                    .is_some_and(|w| w["projectId"] == self.project)
            {
                navigate(ops, t, false);
            } else {
                ops.toast(tr("work.unavailable"), true);
            }
        } else if let Some(key) = id.strip_prefix("child:") {
            if let Some(t) = self.children.iter().find(|c| c.key() == key) {
                navigate(ops, t.clone(), false);
            }
        } else if id == "more" {
            self.limit += PAGE;
            self.revision = None;
        } else if id == "missions" {
            return self.origin.peer(ops, &self.target, "missions");
        } else if id == "refresh" && !self.git.loading {
            self.git.load(&self.target, ops);
        } else if let Some(area) = ["routing", "review", "briefing"]
            .into_iter()
            .find(|k| *k == id)
        {
            desk::launch(ops, self.target.clone(), area);
        }
        SheetFlow::Stay
    }
    fn on_response(
        &mut self,
        _: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if session_owner(&ops.state, &self.target).is_none() {
            return SheetFlow::Close;
        }
        if tag == "children" {
            self.child_error = response_message(result);
            if self.child_error.is_none()
                && let Ok(payload) = result
                && payload["parentAgentId"].as_str() == self.target.id.as_deref()
            {
                self.children = provider_children(&self.target, payload);
            }
        } else {
            self.git.receive(&self.target, tag, result, ops);
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selected_branch_has_ancestors_and_siblings_but_not_foreign_or_cyclic_duplicates() {
        let rows = json!([{"id":"a"},{"id":"b","labels":{"passession.fork-of":"a"}},
            {"id":"c","labels":{"passession.handoff-from":"b"}},
            {"id":"d","parentAgentId":"a"},
            {"id":"remote","labels":{"paseo.parent-agent-id":"a","paseo.parent-server-id":"foreign"}},
            {"id":"x","parentAgentId":"y"},{"id":"y","parentAgentId":"x"}]);
        let agents = rows.as_array().unwrap();
        let branch = lineage_rows(agents.iter(), "here", "c", PAGE);
        assert_eq!(
            branch
                .into_iter()
                .map(|(a, d, k)| (j::text(a, "id"), d, k))
                .collect::<Vec<_>>(),
            [
                ("a", 0, "desk.root"),
                ("b", 1, "desk.fork"),
                ("c", 2, "desk.handoff"),
                ("d", 1, "desk.child")
            ]
        );
        let cycle = lineage_rows(agents.iter(), "here", "x", PAGE);
        assert_eq!(
            cycle
                .iter()
                .map(|(a, _, _)| j::text(a, "id"))
                .collect::<Vec<_>>(),
            ["x", "y"]
        );
        assert_eq!(cycle[0].2, "desk.detached");
    }

    #[test]
    fn perf_large_project_pages_preserve_priority_ties_and_deep_lineage() {
        const COUNT: usize = 4096;
        let rows = (0..COUNT).map(|index| {
            Arc::new(json!({
                "id": index.to_string(), "workspaceId": "ws", "cwd": "/repo",
                "status": "idle", "parentAgentId": index.checked_sub(1).map(|n| n.to_string()),
                "pendingPermissionCount": usize::from(index == COUNT - 1),
            }))
        });
        let directory = paseo_gui_core::DirectorySnapshot {
            workspaces: Arc::new(vec![Arc::new(json!({"id":"ws", "projectId":"p"}))]),
            agents: rows.collect(),
            ..Default::default()
        };
        let record = json!({"serverId":"host", "directoryKey":1, "status":"connected"});
        let host = hosts::Host(&record, Some(&directory));
        let target = PanelTarget::agent("host", "ws", "/repo", &(COUNT - 1).to_string(), "");
        let mut page = Overview::new(target, "p", false, desk::Origin::Direct);
        page.update(host);
        assert!(page.has_more);
        assert_eq!(page.rows.len(), PAGE);
        assert_eq!(page.rows[0].id, (COUNT - 1).to_string());
        assert!(page.rows[0].needs_attention);
        page.limit += PAGE;
        page.update(host);
        for (index, row) in page.rows[1..].iter().enumerate() {
            assert_eq!(row.id, index.to_string());
        }
        page.tree = true;
        page.update(host);
        assert!(page.has_more);
        assert_eq!(page.rows.len(), 2 * PAGE);
        assert_eq!(page.rows[0].id, "0");
        assert_eq!(page.rows.last().unwrap().depth, 2 * PAGE - 1);
    }
}
