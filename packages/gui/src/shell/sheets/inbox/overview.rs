//! Project sessions share the inbox's status and host semantics. Git evidence is
//! scoped to the selected checkout, never inferred from another worktree.
use super::*;
use crate::features::git::{pull_request as pr, wire};
use crate::shell::response_message;
use crate::shell::sheets::{apply_ops, desk, review_center as review, workflows::Body};
use std::collections::{HashMap, HashSet};

pub(in crate::shell::sheets) fn open(
    shell: &mut PsessShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
    origin: desk::Origin,
) {
    show(shell, cx, ui, target, false, origin);
}

pub(crate) fn lineage(
    shell: &mut PsessShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
) {
    show(shell, cx, ui, target, true, desk::Origin::Direct);
}

fn show(
    shell: &mut PsessShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
    tree: bool,
    origin: desk::Origin,
) {
    let Some((host, agent)) = session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let Some(project) = desk::project(host, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let Some(generation) = host.0["connectionGeneration"]
        .as_u64()
        .filter(|_| host.0["live"] == true)
    else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut page = Overview::new(
        target,
        project,
        tree,
        origin,
        generation,
        j::text(agent, "createdAt"),
    );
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
        .filter(|w| {
            w["projectId"] == project && w["archivedAt"].is_null() && w["archivingAt"].is_null()
        })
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
    branch: Option<review::Evidence>,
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
        let error = response_message(result).or_else(|| {
            let payload = result.as_ref().ok()?;
            wire::payload_error(payload)
                .or_else(|| (payload["cwd"] != target.cwd).then(|| tr("work.unavailable")))
        });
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
                    self.branch = Some(failed(message));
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
                    self.branch = Some(review::Evidence {
                        summary: format!(
                            "{} · {}",
                            tr("reviewCenter.branch"),
                            j::text_or(payload, "currentBranch", "HEAD")
                        ),
                        problems: false,
                    });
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
                    self.branch = Some(if payload["isGit"] == false {
                        review::Evidence {
                            summary: tr("reviewCenter.noGit"),
                            problems: false,
                        }
                    } else {
                        failed(tr("reviewCenter.unknown"))
                    });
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

pub(in crate::shell::sheets) struct Row {
    pub id: String,
    pub name: String,
    pub bucket: StatusBucket,
    pub failed_job: bool,
    workspace: String,
    cwd: String,
    created: String,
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
            bucket,
            failed_job: j::int(&agent["backgroundWorkSummary"], "failed", 0) > 0,
            workspace: j::text(agent, "workspaceId").into(),
            cwd: j::text(agent, "cwd").into(),
            created: j::text(agent, "createdAt").into(),
            detail,
            depth,
            needs_attention: matches!(
                bucket,
                StatusBucket::NeedsInput | StatusBucket::Failed | StatusBucket::Attention
            ),
        }
    }

    pub(in crate::shell::sheets) fn target(
        &self,
        state: &CoreState,
        server: &str,
        project: &str,
    ) -> Option<PanelTarget> {
        let target = session(state, server, &self.id)?;
        let (host, agent) = session_owner(state, &target)?;
        let ws = host.workspace(&target.workspace_id)?;
        (desk::project(host, &target) == Some(project)
            && ws["archivingAt"].is_null()
            && target.workspace_id == self.workspace
            && j::text(agent, "cwd") == self.cwd
            && j::text(agent, "createdAt") == self.created
            && (j::int(&agent["backgroundWorkSummary"], "failed", 0) > 0) == self.failed_job
            && work_bucket(agent, jobs(agent)) == self.bucket)
            .then_some(target)
    }
}

fn project_agents<'a>(host: &'a hosts::Host<'a>, project: &str) -> impl Iterator<Item = &'a Value> {
    let ids = workspace_ids(*host, project);
    host.agents().filter(move |a| {
        !hosts::is_archived(a)
            && a["internal"] != true
            && !j::text(a, "id").is_empty()
            && ids.contains(j::text(a, "workspaceId"))
    })
}

pub(in crate::shell::sheets) struct Dashboard {
    pub counts: String,
    pub usage: String,
    pub rows: Vec<Row>,
    pub more: bool,
}

struct Overview {
    target: PanelTarget,
    project: String,
    generation: u64,
    created: String,
    origin: desk::Origin,
    tree: bool,
    has_desk: bool,
    has_home: bool,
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
    fn new(
        target: PanelTarget,
        project: &str,
        tree: bool,
        origin: desk::Origin,
        generation: u64,
        created: &str,
    ) -> Self {
        Self {
            generation,
            created: created.into(),
            project: project.to_owned(),
            target,
            tree,
            origin,
            has_desk: false,
            has_home: false,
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

    fn owns(&self, state: &CoreState) -> bool {
        session_owner(state, &self.target).is_some_and(|(host, agent)| {
            host.0["live"] == true
                && host.0["connectionGeneration"] == self.generation
                && j::text(agent, "createdAt") == self.created
                && desk::project(host, &self.target) == Some(self.project.as_str())
                && host
                    .workspace(&self.target.workspace_id)
                    .is_some_and(|ws| ws["archivingAt"].is_null())
        })
    }

    fn update(&mut self, host: hosts::Host<'_>) {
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
            let rows = lineage_rows(
                project_agents(&host, &self.project),
                &self.target.server_id,
                focus,
                self.limit + 1,
            );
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
        let page = Dashboard::collect(host, &self.project, focus, self.limit, |_, _, _| true);
        self.header
            .push_str(&format!("\n{}\n{}", page.counts, page.usage));
        self.has_more = page.more;
        self.rows = page.rows;
    }
}

impl Dashboard {
    pub(in crate::shell::sheets) fn collect(
        host: hosts::Host<'_>,
        project: &str,
        focus: &str,
        limit: usize,
        include: impl Fn(&Value, StatusBucket, bool) -> bool,
    ) -> Self {
        let mut ranked = Vec::new();
        let mut running = 0;
        let mut waiting = 0;
        let mut failed = 0;
        let mut review = 0;
        let mut background = 0_usize;
        let mut tokens = 0_u64;
        let mut cost = 0.0;
        let mut reports = 0;
        let mut has_tokens = false;
        let mut has_cost = false;
        for (index, agent) in project_agents(&host, project).enumerate() {
            let jobs = jobs(agent);
            let bucket = work_bucket(agent, jobs);
            if !include(agent, bucket, jobs.is_some()) {
                continue;
            }
            background = background.saturating_add(jobs.map_or(0, |j| j.0));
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
            let usd = usage["totalCostUsd"].as_f64();
            if input.is_some() || output.is_some() || usd.is_some() {
                reports += 1;
            }
            if input.is_some() || output.is_some() {
                has_tokens = true;
                tokens = tokens
                    .saturating_add(input.unwrap_or(0))
                    .saturating_add(output.unwrap_or(0));
            }
            if let Some(usd) = usd {
                has_cost = true;
                cost += usd;
            }
        }
        let counts = tr_args(
            "desk.counts",
            &[
                ("all", &ranked.len().to_string()),
                ("working", &running.to_string()),
                ("waiting", &waiting.to_string()),
                ("failed", &failed.to_string()),
                ("review", &review.to_string()),
                ("background", &background.to_string()),
            ],
        );
        let usage = tr_args(
            "desk.usage",
            &[
                (
                    "tokens",
                    &if has_tokens {
                        tokens.to_string()
                    } else {
                        "—".into()
                    },
                ),
                ("reports", &reports.to_string()),
                (
                    "cost",
                    &if has_cost {
                        format!("${cost:.2}")
                    } else {
                        "—".into()
                    },
                ),
            ],
        );
        // Keep the full aggregate but only sort and format the requested page.
        // The source index preserves directory order when activity times tie.
        let more = ranked.len() > limit;
        if more {
            ranked.select_nth_unstable_by_key(limit, |r| r.0);
            ranked.truncate(limit);
        }
        ranked.sort_unstable_by_key(|r| r.0);
        let rows = ranked
            .into_iter()
            .map(|(_, agent, bucket)| Row::new(agent, focus, bucket, 0, j::text(agent, "provider")))
            .collect();
        Self {
            counts,
            usage,
            rows,
            more,
        }
    }
}

pub(in crate::shell::sheets) fn draw_rows(body: &mut Body, rows: &[Row], more: bool) {
    let list = desk::ListRows::new(body.ui, body.cx);
    for row in rows {
        let y = body.y;
        body.y += list.height;
        if body
            .ui
            .hits
            .clip_bounds(rect(body.x, y, body.w, list.height))
            .size
            .y
            <= 0.0
        {
            continue;
        }
        let indent = (row.depth.min(8) as f64 * 14.0).min(body.w * 0.3);
        let icon = if row.needs_attention {
            "bell"
        } else if row.depth > 0 {
            "git-branch"
        } else {
            "message-square"
        };
        let hit = format!("row:{}", row.id);
        list.draw(
            body.ui,
            body.cx,
            rect(body.x + indent, y, body.w - indent, list.height),
            body.interactive.then_some(hit.as_str()),
            Some(icon),
            &row.name,
            &row.detail,
        );
    }
    if more {
        body.action("more", "chevron-down", &tr("work.more"));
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
    fn sync(&mut self, _: &PsessShell, state: &CoreState) {
        let Some(host) = live_host(state, &self.target.server_id).filter(|host| {
            host.0["live"] == true && host.0["connectionGeneration"] == self.generation
        }) else {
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
        self.has_home =
            !self.tree && desk::tools(state, &self.target).any(|(area, _)| area == "workhome");
        self.available = self.owns(state);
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
        if self.has_home {
            top += action_label(
                ui,
                cx,
                rect(x, top, w, 0.0),
                interactive.then_some("workhome"),
                &desk::label("workhome"),
                Some("layout-dashboard"),
                true,
                None,
            )
            .size
            .y;
        }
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
                top += hint(ui, cx, x, top, w, &branch.summary, branch.problems);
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
        let mut body = Body {
            ui,
            cx,
            x,
            y: top,
            w,
            interactive,
        };
        draw_rows(&mut body, &self.rows, self.has_more);
        top = body.y;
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
        if !self.available || !self.owns(&ops.state) {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Close;
        }
        if let Some(agent) = id.strip_prefix("row:") {
            if let Some(t) = self
                .rows
                .iter()
                .find(|row| row.id == agent)
                .and_then(|row| row.target(&ops.state, &self.target.server_id, &self.project))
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
        } else if id == "workhome" && self.has_home {
            desk::launch(ops, self.target.clone(), "workhome");
            return SheetFlow::Close;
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
        if !self.owns(&ops.state) {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Close;
        }
        if tag == "children" {
            self.child_error = response_message(result).or_else(|| {
                (result.as_ref().ok()?["parentAgentId"].as_str() != self.target.id.as_deref())
                    .then(|| tr("work.unavailable"))
            });
            if self.child_error.is_none()
                && let Ok(payload) = result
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
        let directory = psess_gui_core::DirectorySnapshot {
            workspaces: Arc::new(vec![Arc::new(json!({"id":"ws", "projectId":"p"}))]),
            agents: rows.collect(),
            ..Default::default()
        };
        let record = json!({"serverId":"host", "directoryKey":1, "status":"connected"});
        let host = hosts::Host(&record, Some(&directory));
        let target = PanelTarget::agent("host", "ws", "/repo", &(COUNT - 1).to_string(), "");
        let mut page = Overview::new(target, "p", false, desk::Origin::Direct, 1, "");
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
