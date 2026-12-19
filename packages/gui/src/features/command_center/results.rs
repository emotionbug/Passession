//! Command Center results: contribution sections ordered by match quality,
//! with recency tie-breaks and keyboard reveal geometry.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ops::Range;

use serde_json::Value;

use super::matching::{MatchScore, Matcher, compare_scores};
use crate::common::{TabPlacement, UiEffect, widgets::agent_status_bucket};
use crate::features::workspace::{i18n::t, rpc::str_of};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Agent,
    File,
    Action,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Picker,
    Sessions,
    Models,
    Files,
    Commands,
    Settings,
    Tools,
}

impl Filter {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::All => "palette.all",
            Self::Picker => "palette.filter",
            Self::Sessions => "shell.commandCenter.sessions",
            Self::Models => "palette.models",
            Self::Files => "shell.commandCenter.files",
            Self::Commands => "palette.commands",
            Self::Settings => "sidebar.actions.settings",
            Self::Tools => "palette.tools",
        }
    }

    pub(super) fn icon(self) -> &'static str {
        match self {
            Self::All => "search",
            Self::Picker => "list-filter",
            Self::Sessions => "message-square",
            Self::Models => "bot",
            Self::Files => "files",
            Self::Commands => "square-terminal",
            Self::Settings => "settings",
            Self::Tools => "blocks",
        }
    }
}

/// What a chosen row does. Filters stay inside the palette.
#[derive(Clone, Debug)]
pub enum Run {
    Filter(Filter),
    /// A shell command (`onCommand: _execute`).
    Command(String, Value),
    Effect(UiEffect),
    /// Toast an error instead of acting.
    Error(String),
}

#[derive(Clone, Debug)]
pub enum Icon {
    None,
    Glyph(&'static str),
    Provider {
        provider: String,
        bucket: Option<crate::common::widgets::StatusBucket>,
    },
    File(String),
}

/// 0 when every token matched visible text, 1 when one only matched a hidden keyword.
#[derive(Clone, Copy, Debug)]
pub struct Score {
    pub field_rank: i64,
    pub matched: MatchScore,
}

#[derive(Clone, Debug)]
pub struct ResultRow {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    pub subtitle: String,
    /// Activity time in ms since epoch.
    pub activity_at: Option<i64>,
    /// Stable tie-breaker across recency changes: host order, then directory slot.
    session_order: (usize, usize),
    pub shortcut: String,
    pub icon: Icon,
    pub score: Option<Score>,
    pub run: Run,
}

impl ResultRow {
    pub fn new(id: impl Into<String>, kind: Kind, title: impl Into<String>, run: Run) -> Self {
        Self {
            id: id.into(),
            kind,
            title: title.into(),
            subtitle: String::new(),
            activity_at: None,
            session_order: (0, 0),
            shortcut: String::new(),
            icon: Icon::None,
            score: None,
            run,
        }
    }

    pub fn two_line(&self) -> bool {
        self.kind == Kind::Agent || (self.kind == Kind::Action && !self.subtitle.is_empty())
    }
}

impl Score {
    pub(super) fn for_fields<'a>(
        matcher: &mut Matcher,
        visible: &[&str],
        hidden: impl IntoIterator<Item = &'a str>,
    ) -> Option<Self> {
        let (matched, needs_hidden) = matcher.score(visible, hidden)?;
        Some(Self {
            field_rank: i64::from(needs_hidden),
            matched,
        })
    }
}

pub fn score_fields(query: &str, visible: &[&str], hidden: &[String]) -> Option<Score> {
    Score::for_fields(
        &mut Matcher::new(query, false),
        visible,
        hidden.iter().map(String::as_str),
    )
}

pub(super) fn compare(a: &Score, b: &Score) -> Ordering {
    a.field_rank
        .cmp(&b.field_rank)
        .then_with(|| compare_scores(&a.matched, &b.matched))
}

fn session_order(a: &ResultRow, b: &ResultRow) -> Ordering {
    match (&a.score, &b.score) {
        (Some(a), Some(b)) => compare(a, b),
        _ => Ordering::Equal,
    }
    .then_with(|| b.activity_at.unwrap_or(0).cmp(&a.activity_at.unwrap_or(0)))
    .then_with(|| a.session_order.cmp(&b.session_order))
}

const RECENT: usize = 5;

#[derive(Clone, Copy)]
pub(super) struct Session<'a> {
    pub order: (usize, usize),
    pub server: &'a str,
    pub label: Option<&'a str>,
    pub agent: &'a Value,
}

impl Session<'_> {
    fn activity(self) -> Option<i64> {
        super::parse_ms(
            self.agent
                .get("lastActivityAt")
                .filter(|v| !v.is_null())
                .or_else(|| self.agent.get("updatedAt")),
        )
    }

    fn row(
        self,
        matcher: &mut Matcher,
        activity: impl FnOnce() -> Option<i64>,
    ) -> Option<ResultRow> {
        let agent = self.agent;
        let cwd = str_of(agent, "cwd");
        let title =
            agent_label(str_of(agent, "title")).unwrap_or_else(|| t("workspace.tabs.loading"));
        let subtitle = join_subtitle(&[self.label, Some(&super::shorten(cwd))]);
        let provider = str_of(agent, "provider");
        let score = if matcher.is_empty() {
            None
        } else {
            Some(Score::for_fields(
                matcher,
                &[&title, &subtitle],
                [
                    cwd,
                    str_of(agent, "id"),
                    provider,
                    str_of(agent, "model"),
                    self.server,
                ],
            )?)
        };
        // The target owns a copy of the directory's project data. Build it only
        // after matching or selecting the recent list, never for discarded rows.
        let target = crate::shell::commands::navigation_agent_target(self.server, agent, None);
        let mut row = ResultRow::new(
            target.key(),
            Kind::Agent,
            title,
            Run::Effect(UiEffect::OpenTab {
                target,
                placement: TabPlacement::Main,
            }),
        );
        row.subtitle = subtitle;
        row.score = score;
        row.activity_at = activity();
        row.session_order = self.order;
        row.icon = Icon::Provider {
            provider: provider.to_owned(),
            bucket: Some(agent_status_bucket(agent)),
        };
        Some(row)
    }
}

/// With a query, compete with commands on match quality. Otherwise show
/// recent sessions in All and the whole directory in the Sessions filter.
pub(super) fn rank_built_in<'a>(
    sessions: impl Iterator<Item = Session<'a>>,
    query: &str,
    show_all: bool,
) -> Vec<ResultRow> {
    let mut matcher = Matcher::new(query, false);
    if matcher.is_empty() && !show_all {
        // Stable ties follow host and directory order, even at the cutoff.
        let mut recent: Vec<(Option<i64>, Session<'a>)> = Vec::with_capacity(RECENT);
        for session in sessions {
            let at = session.activity();
            let position = recent.partition_point(|(time, _)| time.unwrap_or(0) >= at.unwrap_or(0));
            if position < RECENT {
                if recent.len() == RECENT {
                    recent.pop();
                }
                recent.insert(position, (at, session));
            }
        }
        return recent
            .into_iter()
            .filter_map(|(at, session)| session.row(&mut matcher, || at))
            .collect();
    }
    let mut rows: Vec<_> = sessions
        .filter_map(|s| s.row(&mut matcher, || s.activity()))
        .collect();
    rows.sort_unstable_by(session_order);
    rows
}

/// A registered action (presentation kind "action").
#[derive(Clone, Debug)]
pub struct Contribution {
    pub id: String,
    pub group: String,
    pub group_rank: i64,
    pub rank: i64,
    pub keywords: Vec<String>,
    /// Listed only once something has been typed.
    pub query_only: bool,
    pub title: String,
    pub section_title: String,
    pub icon: &'static str,
    pub shortcut: String,
    pub run: Run,
}

/// Registry order: group rank, group, rank, id.
pub fn compare_contributions(a: &Contribution, b: &Contribution) -> Ordering {
    a.group_rank
        .cmp(&b.group_rank)
        .then_with(|| a.group.cmp(&b.group))
        .then(a.rank.cmp(&b.rank))
        .then_with(|| a.id.cmp(&b.id))
}

#[derive(Clone, Debug)]
pub struct Section {
    pub id: String,
    /// 0: contribution sections that reorder by match quality; 1: pinned below them.
    pub band: i64,
    pub rank: i64,
    pub title: Option<String>,
    pub results: Vec<ResultRow>,
    pub score: Option<Score>,
}

fn compare_sections(a: &Section, b: &Section) -> Ordering {
    a.band
        .cmp(&b.band)
        .then_with(|| match (&a.score, &b.score) {
            (Some(x), Some(y)) => compare(x, y),
            _ => Ordering::Equal,
        })
        .then(a.rank.cmp(&b.rank))
        .then_with(|| a.id.cmp(&b.id))
}

/// `buildContributionSections`: query-only rows drop out with no query; with one, the score
/// filters and both rows and sections sort by it.
pub fn contribution_sections(contributions: &[Contribution], query: &str) -> Vec<Section> {
    let mut matcher = Matcher::new(query, false);
    let has_query = !matcher.is_empty();
    let mut sections: Vec<Section> = Vec::new();
    for contribution in contributions {
        if contribution.query_only && !has_query {
            continue;
        }
        let score = if has_query {
            match Score::for_fields(
                &mut matcher,
                &[&contribution.title],
                contribution.keywords.iter().map(String::as_str),
            ) {
                Some(score) => Some(score),
                None => continue,
            }
        } else {
            None
        };
        let position = match sections.iter().position(|s| s.id == contribution.group) {
            Some(position) => position,
            None => {
                sections.push(Section {
                    id: contribution.group.clone(),
                    band: 0,
                    rank: contribution.group_rank,
                    title: Some(contribution.section_title.clone()),
                    results: Vec::new(),
                    score: None,
                });
                sections.len() - 1
            }
        };
        let section = &mut sections[position];
        let mut row = ResultRow::new(
            contribution.id.clone(),
            Kind::Action,
            contribution.title.clone(),
            contribution.run.clone(),
        );
        row.shortcut = contribution.shortcut.clone();
        row.icon = Icon::Glyph(contribution.icon);
        row.score = score;
        section.results.push(row);
        if let Some(score) = score
            && section.score.is_none_or(|s| compare(&score, &s).is_lt())
        {
            section.score = Some(score);
        }
    }
    if !has_query {
        return sections;
    }
    // Stable sort preserves registry order on ties.
    for section in &mut sections {
        section
            .results
            .sort_by(|a, b| compare(&a.score.unwrap(), &b.score.unwrap()));
    }
    sections.sort_by(compare_sections);
    sections
}

/// One projected list row (`projectCommandCenterRows` over `list-metrics.ts`).
#[derive(Clone, Debug)]
pub enum ListRow {
    Section {
        title: Option<String>,
        divider: bool,
    },
    Result(Box<ResultRow>),
}

pub struct Projection {
    pub rows: Vec<ListRow>,
    /// Row index of each selectable result, in order.
    pub selectable: Vec<usize>,
    sessions: Range<usize>,
    positions: HashMap<(usize, usize), usize>,
}

impl Projection {
    pub(super) fn has_sessions(&self) -> bool {
        !self.sessions.is_empty()
    }

    /// Activity cannot change match scores, section order, heights or selectable indices.
    /// Rotate the affected slice of boxed rows, retaining the matched text and tab targets.
    /// `None` means a recent row may have fallen behind an unprojected sixth session.
    pub(super) fn refresh_session(
        &mut self,
        session: Session<'_>,
        recent: bool,
    ) -> Option<Range<usize>> {
        fn row(item: &ListRow) -> &ResultRow {
            match item {
                ListRow::Result(row) => row,
                ListRow::Section { .. } => unreachable!(),
            }
        }
        let range = self.sessions.clone();
        let existing = self.positions.get(&session.order).copied();
        if range.is_empty() || (!recent && existing.is_none()) {
            return Some(0..0);
        }
        let at = session.activity();
        if recent && range.len() == RECENT {
            let last = row(&self.rows[range.end - 1]);
            let time = at.unwrap_or(0);
            let cutoff = last.activity_at.unwrap_or(0);
            if time < cutoff || (time == cutoff && session.order > last.session_order) {
                return existing.is_none().then_some(0..0);
            }
        }
        let index = existing.unwrap_or(range.end - 1);
        let ListRow::Result(result) = &mut self.rows[index] else {
            unreachable!()
        };
        if existing.is_some() {
            if result.activity_at == at {
                return Some(0..0);
            }
            result.activity_at = at;
        } else {
            // Only a new member of the recent five needs its own navigation target.
            self.positions.remove(&result.session_order);
            **result = session.row(&mut Matcher::new("", false), || at).unwrap();
        }
        let current = row(&self.rows[index]);
        let before = |item: &ListRow| session_order(row(item), current).is_lt();
        let start = range.start + self.rows[range.start..index].partition_point(before);
        let end = index + 1 + self.rows[index + 1..range.end].partition_point(before);
        if start < index {
            self.rows[start..=index].rotate_right(1);
        } else if end > index + 1 {
            self.rows[index..end].rotate_left(1);
        }
        for position in start..end {
            self.positions
                .insert(row(&self.rows[position]).session_order, position);
        }
        Some(start..end)
    }
}

pub fn project_rows(mut sections: Vec<Section>) -> Projection {
    sections.retain(|s| !s.results.is_empty());
    sections.sort_by(compare_sections);
    let mut rows = Vec::new();
    let mut selectable = Vec::new();
    let mut sessions = 0..0;
    let mut positions = HashMap::new();
    for (index, section) in sections.into_iter().enumerate() {
        let divider = index > 0;
        if divider || section.title.is_some() {
            rows.push(ListRow::Section {
                title: section.title,
                divider,
            });
        }
        if section.id == "sessions" {
            sessions = rows.len()..rows.len() + section.results.len();
            positions.reserve(section.results.len());
            for (index, result) in sessions.clone().zip(&section.results) {
                positions.insert(result.session_order, index);
            }
        }
        for result in section.results {
            selectable.push(rows.len());
            rows.push(ListRow::Result(Box::new(result)));
        }
    }
    Projection {
        rows,
        selectable,
        sessions,
        positions,
    }
}

/// A section's rule band: 8px either side of the 1px rule.
pub const SECTION_DIVIDER_HEIGHT: f64 = 17.0;
/// A section's small muted label line.
pub const SECTION_TITLE_HEIGHT: f64 = 32.0;

/// Vertical result-row padding: 6px, or 12px so compact rows are 44px touch targets.
pub fn row_inset(compact: bool) -> f64 {
    if compact { 12.0 } else { 6.0 }
}

/// The fixed height each row is drawn at, so the panel can size to its rows and reveal one
/// exactly without measuring.
pub fn row_height(row: &ListRow, compact: bool) -> f64 {
    match row {
        ListRow::Section { title, divider } => {
            let rule = if *divider {
                SECTION_DIVIDER_HEIGHT
            } else {
                0.0
            };
            let label = if title.as_deref().is_some_and(|t| !t.is_empty()) {
                crate::shell::chrome::text_line_height(SECTION_TITLE_HEIGHT, 12.0)
            } else {
                0.0
            };
            rule + label
        }
        // One 20px line, or an 18px title over a 16px subtitle.
        ListRow::Result(result) => {
            let lines = if result.two_line() {
                crate::shell::chrome::text_line_height(18.0, 14.0)
                    + crate::shell::chrome::text_line_height(16.0, 12.0)
            } else {
                crate::shell::chrome::text_line_height(20.0, 14.0)
            };
            lines + 2.0 * row_inset(compact)
        }
    }
}

/// The list viewport for rows of `heights` under `max`: all of them when they fit, else the
/// leading rows that fit whole, so the unscrolled list never ends mid-row.
pub fn list_height(heights: &[f64], max: f64) -> f64 {
    let max = max.max(0.0);
    let mut total = 0.0;
    for height in heights {
        if total + height > max + 0.5 {
            // A first row taller than the room still gets the room.
            return if total > 0.0 { total } else { max };
        }
        total += height;
    }
    total
}

/// The list anchor `(first_id, first_scroll)` that places content offset `y` at the top.
fn anchor_at(heights: &[f64], y: f64) -> (usize, f64) {
    let mut top = 0.0;
    for (index, height) in heights.iter().enumerate() {
        if y < top + height - 0.01 {
            return (index, top - y);
        }
        top += height;
    }
    let last = heights.len().saturating_sub(1);
    (last, top - heights.get(last).copied().unwrap_or(0.0) - y)
}

/// The anchor that shows rows `top..=bottom` whole in a `viewport`-tall list currently at
/// `(first_id, first_scroll)`, moving as little as possible; `None` when they already are.
/// A span taller than the viewport shows its top.
pub fn reveal_anchor(
    heights: &[f64],
    (first_id, first_scroll): (usize, f64),
    viewport: f64,
    top: usize,
    bottom: usize,
) -> Option<(usize, f64)> {
    let offset = |index: usize| heights[..index.min(heights.len())].iter().sum::<f64>();
    let total = offset(heights.len());
    let current = offset(first_id) - first_scroll;
    let start = offset(top);
    let end = offset(bottom + 1);
    let target = if start < current - 0.5 {
        start
    } else if end > current + viewport + 0.5 {
        (end - viewport).min(start)
    } else {
        return None;
    };
    Some(anchor_at(
        heights,
        target.clamp(0.0, (total - viewport).max(0.0)),
    ))
}

/// The rows to keep in view for the selected row: the row and, when it opens its section, the
/// section header above it.
pub fn reveal_span(rows: &[ListRow], index: usize) -> (usize, usize) {
    let top = match index.checked_sub(1).and_then(|i| rows.get(i)) {
        Some(ListRow::Section { .. }) => index - 1,
        _ => index,
    };
    (top, index)
}

/// `_joinSubtitle`.
pub fn join_subtitle(parts: &[Option<&str>]) -> String {
    parts
        .iter()
        .flatten()
        .filter(|p| !p.trim().is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" · ")
}

/// `describeWorkspaceFilePath`: (path, name, directory).
pub fn describe_file_path(path: &str) -> (String, String, String) {
    let normalized = path.replace('\\', "/");
    match normalized.rfind('/') {
        Some(index) => (
            normalized.clone(),
            normalized[index + 1..].to_owned(),
            normalized[..index].to_owned(),
        ),
        None => (normalized.clone(), normalized.clone(), String::new()),
    }
}

/// `resolveAgentLabel`: blank and the placeholder "New agent" have no label.
pub fn agent_label(title: &str) -> Option<String> {
    let trimmed = title.trim();
    (!trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("new agent")).then(|| trimmed.to_owned())
}

/// `pickAttentionAgent`: the top-level attention agent with the most urgent reason
/// (permission, error, finished), oldest first; the first listed wins a tie.
pub(super) fn pick_attention_agent<'a>(
    sessions: impl Iterator<Item = Session<'a>>,
) -> Option<Session<'a>> {
    let mut selected: Option<(i64, i64, Session<'a>)> = None;
    for session in sessions {
        let agent = session.agent;
        if agent.get("requiresAttention") != Some(&Value::Bool(true))
            || !str_of(agent, "parentAgentId").is_empty()
        {
            continue;
        }
        let priority = match str_of(agent, "attentionReason") {
            "permission" => 0,
            "error" => 1,
            "finished" => 2,
            _ => continue,
        };
        let timestamp = super::parse_ms(agent.get("attentionTimestamp")).unwrap_or(i64::MAX);
        if selected
            .as_ref()
            .is_none_or(|(p, t, _)| priority < *p || (priority == *p && timestamp < *t))
        {
            selected = Some((priority, timestamp, session));
        }
    }
    selected.map(|(_, _, agent)| agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, title: &str, at: i64) -> ResultRow {
        let mut row = ResultRow::new(id, Kind::Agent, title, Run::Error(String::new()));
        row.activity_at = Some(at);
        row
    }

    fn sessions(agents: &[Value]) -> impl Iterator<Item = Session<'_>> {
        agents.iter().enumerate().map(|(slot, agent)| Session {
            order: (0, slot),
            server: str_of(agent, "serverId"),
            label: None,
            agent,
        })
    }

    fn agent(id: usize, title: &str, at: usize) -> Value {
        serde_json::json!({
            "serverId":"here", "id":id.to_string(), "title":title, "cwd":"/work",
            "updatedAt": format!("2026-01-01T00:00:{at:02}Z")
        })
    }

    #[test]
    fn built_in_rows_take_five_most_recent_without_query() {
        let agents: Vec<_> = (0..7).map(|i| agent(i, &i.to_string(), i)).collect();
        let ranked = rank_built_in(sessions(&agents), "", false);
        assert_eq!(
            ranked.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(),
            ["6", "5", "4", "3", "2"]
        );
    }

    #[test]
    fn scoped_sessions_keep_older_matches_and_exact_titles_beat_recent_substrings() {
        let agents: Vec<_> = (0..7)
            .map(|i| agent(i, if i == 0 { "build" } else { "rebuild" }, i))
            .collect();
        let ranked = rank_built_in(sessions(&agents), "", true);
        assert_eq!(ranked.last().unwrap().title, "build");
        let ranked = rank_built_in(sessions(&agents), "build", false);
        assert_eq!(ranked[0].title, "build");
        assert_eq!(
            ranked[1].activity_at,
            super::super::parse_ms(agents[6].get("updatedAt"))
        );
    }

    #[test]
    fn perf_recent_sessions_keep_ties_and_search_finds_older_hidden_labels() {
        let mut agents: Vec<_> = (0..4096).map(|i| agent(i, &i.to_string(), 1)).collect();
        agents[4095]["lastActivityAt"] = serde_json::json!("2026-01-02T00:00:00Z");
        agents[4094]["model"] = serde_json::json!("distinct-model");
        let ranked = rank_built_in(sessions(&agents), "", false);
        assert_eq!(
            ranked.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(),
            ["4095", "0", "1", "2", "3"]
        );
        let matches = rank_built_in(sessions(&agents[4093..]), "distinct-model", false);
        assert_eq!(matches[0].title, "4094");
    }

    fn projected(agents: &[Value], query: &str, show_all: bool) -> Projection {
        let results = rank_built_in(sessions(agents), query, show_all);
        project_rows(vec![Section {
            id: "sessions".into(),
            band: 0,
            rank: 0,
            title: Some("Sessions".into()),
            score: results.first().and_then(|row| row.score),
            results,
        }])
    }

    fn projected_slots(projection: &Projection) -> Vec<usize> {
        projection
            .rows
            .iter()
            .filter_map(|row| match row {
                ListRow::Result(result) => Some(result.session_order.1),
                ListRow::Section { .. } => None,
            })
            .collect()
    }

    #[test]
    fn recency_keeps_search_scores_and_restores_directory_order_on_ties() {
        let mut agents = [
            agent(0, "build", 1),
            agent(1, "build", 2),
            agent(2, "rebuild", 3),
            agent(3, "other", 4),
        ];
        let mut projection = projected(&agents, "build", false);
        assert_eq!(projected_slots(&projection), [1, 0, 2]);
        agents[0]["lastActivityAt"] = agents[1]["updatedAt"].clone();
        let first = sessions(&agents).next().unwrap();
        assert_eq!(projection.refresh_session(first, false), Some(1..3));
        assert_eq!(projected_slots(&projection), [0, 1, 2]);
        agents[0]["updatedAt"] = serde_json::json!("2026-02-01T00:00:00Z");
        let first = sessions(&agents).next().unwrap();
        assert_eq!(projection.refresh_session(first, false), Some(0..0));
        agents[0]["lastActivityAt"] = serde_json::json!("2025-01-01T00:00:00Z");
        let first = sessions(&agents).next().unwrap();
        assert_eq!(projection.refresh_session(first, false), Some(1..3));
        assert_eq!(projected_slots(&projection), [1, 0, 2]);
        let unmatched = sessions(&agents).last().unwrap();
        assert_eq!(projection.refresh_session(unmatched, false), Some(0..0));
    }

    #[test]
    fn recency_promotes_unlisted_sessions_at_the_recent_cutoff_and_evicts_old_targets() {
        let mut agents: Vec<_> = (0..7).map(|id| agent(id, "Build", 1)).collect();
        let mut projection = projected(&agents, "", false);
        assert_eq!(projected_slots(&projection), [0, 1, 2, 3, 4]);
        for slot in [6, 4] {
            agents[slot]["updatedAt"] = serde_json::json!("2026-02-01T00:00:00Z");
            let promoted = sessions(&agents).nth(slot).unwrap();
            assert_eq!(projection.refresh_session(promoted, true), Some(1..6));
        }
        assert_eq!(projected_slots(&projection), [4, 6, 0, 1, 2]);
        let ListRow::Result(first) = &projection.rows[1] else {
            panic!()
        };
        let Run::Effect(UiEffect::OpenTab { target, .. }) = &first.run else {
            panic!()
        };
        assert_eq!(target.id.as_deref(), Some("4"));
        assert_eq!(
            first.activity_at,
            super::super::parse_ms(agents[4].get("updatedAt"))
        );

        // A clock correction can let a previously unlisted session back in.
        agents[4]["updatedAt"] = serde_json::json!("2025-01-01T00:00:00Z");
        let corrected = sessions(&agents).nth(4).unwrap();
        assert!(projection.refresh_session(corrected, true).is_none());
        assert_eq!(
            projected_slots(&projected(&agents, "", false)),
            [6, 0, 1, 2, 3]
        );
    }

    #[test]
    fn search_uses_hidden_fields_for_every_token_only_after_a_visible_miss() {
        let mut matcher = Matcher::new("main 설정", false);
        let score = Score::for_fields(&mut matcher, &["remain"], ["main", "설정"]).unwrap();
        assert_eq!(score.field_rank, 1);
        assert_eq!(score.matched.tier, 0);
        assert_eq!(score.matched.spread, Some(6));

        let visible = Score::for_fields(&mut matcher, &["remain", "설정"], ["main"]).unwrap();
        assert_eq!(visible.field_rank, 0);
        assert_eq!(visible.matched.tier, super::super::matching::TIER_SUBSTRING);
        assert!(compare(&visible, &score).is_lt());
        assert!(Score::for_fields(&mut matcher, &["main"], []).is_none());
        let reversed = Score::for_fields(&mut matcher, &["설정"], ["main"]).unwrap();
        assert_eq!(reversed.matched, score.matched);
    }

    #[test]
    fn attention_priority_and_age() {
        let agents = [
            serde_json::json!({"id": "f", "requiresAttention": true, "attentionReason": "finished"}),
            serde_json::json!({"id": "e2", "requiresAttention": true, "attentionReason": "error", "attentionTimestamp": "2026-01-02T00:00:00Z"}),
            serde_json::json!({"id": "e1", "requiresAttention": true, "attentionReason": "error", "attentionTimestamp": "2026-01-01T00:00:00Z"}),
        ];
        assert_eq!(
            pick_attention_agent(sessions(&agents)).unwrap().agent,
            &agents[2]
        );
    }

    #[test]
    fn attention_selection_preserves_identity_when_ids_collide() {
        let agents = [
            serde_json::json!({"serverId": "a", "id": "same", "requiresAttention": true, "attentionReason": "finished"}),
            serde_json::json!({"serverId": "b", "id": "same", "requiresAttention": true, "attentionReason": "permission"}),
        ];
        let chosen = pick_attention_agent(sessions(&agents)).unwrap();
        assert_eq!(chosen.server, "b");
        assert!(std::ptr::eq(chosen.agent, &agents[1]));
    }

    fn section(title: Option<&str>, divider: bool) -> ListRow {
        ListRow::Section {
            title: title.map(str::to_owned),
            divider,
        }
    }

    fn action(id: &str) -> ListRow {
        ListRow::Result(Box::new(ResultRow::new(
            id,
            Kind::Action,
            id,
            Run::Error(String::new()),
        )))
    }

    #[test]
    fn row_heights_are_fixed_and_compact_rows_are_touch_targets() {
        let session = ListRow::Result(Box::new(row("s", "x", 0)));
        let file = ListRow::Result(Box::new(ResultRow::new(
            "f",
            Kind::File,
            "a.rs",
            Run::Error(String::new()),
        )));
        assert_eq!(row_height(&section(Some("A"), false), false), 32.0);
        assert_eq!(row_height(&section(Some("A"), true), false), 49.0);
        assert_eq!(row_height(&section(None, true), false), 17.0);
        assert_eq!(row_height(&action("a"), false), 32.0);
        assert_eq!(row_height(&session, false), 46.0);
        for row in [action("a"), session, file] {
            assert!(row_height(&row, true) >= 44.0);
        }
    }

    /// The reported palette: 9 actions under a titled section, then a divided "Sessions"
    /// section of two-line session rows. Every cap must end the list on a row boundary.
    #[test]
    fn whole_row_cap_with_mixed_rows_and_section_headers() {
        let section_of = |id: &str, band: i64, results: Vec<ResultRow>| Section {
            id: id.into(),
            band,
            rank: 0,
            title: Some(id.into()),
            results,
            score: None,
        };
        let actions = (0..9)
            .map(|i| {
                ResultRow::new(
                    format!("a{i}"),
                    Kind::Action,
                    "x",
                    Run::Error(String::new()),
                )
            })
            .collect();
        let sessions = vec![row("hello", "hello", 2), row("stream", "stream test", 1)];
        let projection = project_rows(vec![
            section_of("Actions", 0, actions),
            section_of("Sessions", 1, sessions),
        ]);
        for compact in [false, true] {
            let heights: Vec<f64> = projection
                .rows
                .iter()
                .map(|r| row_height(r, compact))
                .collect();
            let boundaries: Vec<f64> = heights
                .iter()
                .scan(0.0, |sum, h| {
                    *sum += h;
                    Some(*sum)
                })
                .collect();
            let total = *boundaries.last().unwrap();
            if !compact {
                // 32 + 9 × 32 + (17 + 32) + 2 × 46.
                assert_eq!(total, 461.0);
                // The reported 449px of room ends after "hello", not inside "stream test".
                assert_eq!(list_height(&heights, 449.0), 415.0);
            }
            let mut room = heights[0];
            while room <= total + 10.0 {
                let height = list_height(&heights, room);
                assert!(height <= room + 0.5, "{height} over {room}");
                assert!(
                    boundaries.contains(&height),
                    "{height} is not a row boundary (compact {compact})"
                );
                room += 1.0;
            }
        }
    }

    #[test]
    fn list_height_fits_content_or_ends_on_a_row_boundary() {
        let heights = [32.0, 32.0, 46.0, 46.0];
        assert_eq!(list_height(&heights, 500.0), 156.0);
        assert_eq!(list_height(&heights, 120.0), 110.0);
        assert_eq!(list_height(&heights, 20.0), 20.0);
        assert_eq!(list_height(&[], 300.0), 0.0);
    }

    #[test]
    fn reveal_keeps_rows_whole_and_shows_a_leading_section_header() {
        let heights = [32.0, 32.0, 32.0, 49.0, 46.0, 46.0];
        // Already whole at the top.
        assert_eq!(reveal_anchor(&heights, (0, 0.0), 100.0, 0, 1), None);
        // A header half under the top edge is scrolled back to the top.
        assert_eq!(
            reveal_anchor(&heights, (0, -10.0), 100.0, 0, 1),
            Some((0, 0.0))
        );
        // Moving down bottom-aligns the row: content offset 191 - 100 = 91, inside row 2.
        assert_eq!(
            reveal_anchor(&heights, (0, 0.0), 100.0, 3, 4),
            Some((2, -27.0))
        );
        // Moving up to a section's first row shows its header from the top.
        assert_eq!(
            reveal_anchor(&heights, (5, 0.0), 100.0, 3, 4),
            Some((3, 0.0))
        );
        // Never scrolls past the end of the content (237 - 100 = 137, inside row 3).
        assert_eq!(
            reveal_anchor(&heights, (0, 0.0), 100.0, 5, 5),
            Some((3, -41.0))
        );
    }

    #[test]
    fn reveal_span_includes_the_section_header() {
        let rows = [section(Some("A"), false), action("a"), action("b")];
        assert_eq!(reveal_span(&rows, 1), (0, 1));
        assert_eq!(reveal_span(&rows, 2), (2, 2));
    }
}
