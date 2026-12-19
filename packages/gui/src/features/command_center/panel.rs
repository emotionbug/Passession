//! `CommandCenterPanel` (Flutter `ui/command_center.dart` `_CommandCenter`): the query
//! input with search filters, directory and provider searches, grouped result
//! sections, keyboard selection with reveal-once scrolling and row activation. The DSL
//! lives in `command_center/mod.rs`.

use crate::features::workspace::kit::{WaModalWidgetExt, WaModalWidgetRefExt};
use makepad_widgets::*;
use serde_json::{Value, json};
use std::collections::HashMap;

use super::matching::Matcher;
use super::models::{self, Catalog};
use super::results::{
    self, Contribution, Filter, Icon, Kind, ListRow, Projection, ResultRow, Run, Section,
};
use super::time_ago;
use crate::common::paint::{Font, Painter, TextSpec, rect};
use crate::common::provider_icon::ProviderIconWidgetRefExt;
use crate::common::state_delta::SessionDirectories;
use crate::common::widgets::{StatusMarkWidgetRefExt, SurfaceRole, SurfaceWidgetRefExt};
use crate::common::{PanelTarget, TabPlacement, UiContext, UiEffect};
use crate::features::files::kit::DrawFilesImage;
use crate::features::workspace::host::{self, agent_of};
use crate::features::workspace::i18n::{t, ta};
use crate::features::workspace::kit::{
    WaButtonWidgetRefExt, WaIconWidgetRefExt, WaInputWidgetExt, WaInputWidgetRefExt, set_optional,
};
use crate::features::workspace::rpc::{Pending, array_of, new_id, object_of, str_of, str_or};
use crate::shell::shortcuts::Router;

/// A directory file row: (path, name, directory).
type FileEntry = (String, String, String);

/// A debounced file search: (generation, host, cwd, query).
type PendingSearch = (u64, String, String, String);

/// The chrome around the list before it was first measured: the 52px query header, its
/// rule, the 6px list end and the desktop footer.
const ESTIMATED_CHROME: f64 = 96.0;

#[derive(Clone, Debug)]
enum Req {
    Files { generation: u64 },
}

#[derive(Live, LiveHook, Widget)]
pub struct CommandCenterPanel {
    #[deref]
    view: View,
    #[rust]
    open: bool,
    #[rust]
    filter: Filter,
    #[rust]
    shortcuts: Router,
    #[rust]
    models: Catalog,
    #[rust]
    query: String,
    #[rust]
    focus_query: bool,
    // `workspace-file-search.ts`
    #[rust]
    file_timer: Timer,
    #[rust]
    file_generation: u64,
    #[rust]
    file_request: Option<String>,
    #[rust]
    file_entries: Vec<FileEntry>,
    #[rust]
    file_loading: bool,
    #[rust]
    file_error: Option<String>,
    #[rust]
    pending_search: Option<PendingSearch>,
    #[rust]
    pending: Pending<Req>,
    // `interaction.ts`: the selection persists; permission to move the viewport lasts for
    // one user command.
    #[rust]
    active_id: Option<String>,
    #[rust]
    moved: bool,
    #[rust]
    reveal_pending: bool,
    /// The rows were replaced (opened, query or scope changed): the list starts at its top.
    #[rust]
    scroll_reset: bool,
    #[rust]
    projection: Option<Projection>,
    #[rust]
    session_directories: SessionDirectories,
    #[rust]
    recency_timer: Timer,
    #[rust]
    compact: bool,
    #[rust]
    pending_effects: Vec<UiEffect>,
    /// Files state revision (material file icons decode off the GUI thread).
    #[rust]
    files_revision: u64,
    /// Last applied (sheet, pass size, safe insets top/right/bottom-occlusion/left).
    #[rust]
    panel_bounds: Option<(bool, DVec2, [f64; 4])>,
    /// The panel's height cap for those bounds.
    #[rust]
    max_height: f64,
    /// The list height last applied.
    #[rust]
    list_height: f64,
    /// Measured height of everything around the list (query header, notices, footer).
    #[rust]
    chrome: Option<f64>,
    /// Avoid rebuilding every search result on caret blinks and hover redraws.
    #[rust]
    presentation_key: Option<(Option<String>, u64)>,
    /// Another layout pass after the chrome changed during drawing.
    #[rust]
    relayout: NextFrame,
    #[rust]
    row_heights: Vec<f64>,
    #[rust]
    height_key: Option<(bool, u64)>,
    #[rust]
    row_layouts: HashMap<WidgetUid, (f64, f64)>,
    #[rust]
    row_query: String,
}

// ---------------------------------------------------------------------------------------------
// Row primitives

/// One run of a [`WaMatchText`]: its text, the char ranges the query marked, and whether its
/// unmarked parts are muted.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MatchSpan {
    pub text: String,
    pub marks: Vec<(usize, usize)>,
    pub muted: bool,
}

impl MatchSpan {
    fn new(text: &str, matcher: &mut Matcher, muted: bool) -> Self {
        let marks = matcher.highlights(text);
        Self {
            text: text.to_owned(),
            marks,
            muted,
        }
    }
}

/// Original `HighlightedText`: one line of spans with the query's marked runs on a surface3
/// tint in the foreground colour, ellipsized; `tail` (the timestamp) follows the text, is never
/// marked and never truncated.
#[derive(Live, LiveHook, Widget)]
pub struct WaMatchText {
    #[rust(DrawList2d::new(cx))]
    list: DrawList2d,
    #[live]
    #[redraw]
    painter: Painter,
    #[walk]
    walk: Walk,
    #[visible]
    #[live(true)]
    visible: bool,
    /// Authored px.
    #[live(14.0)]
    size: f64,
    #[live(20.0)]
    line_height: f64,
    #[rust]
    spans: Vec<MatchSpan>,
    #[rust]
    activity_at: Option<i64>,
}

impl Widget for WaMatchText {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        if !self.visible {
            return DrawStep::done();
        }
        let p = crate::theme::current_palette();
        let t = crate::theme::current_typography();
        let walk = Walk {
            height: Size::Fixed(self.line_height),
            ..walk
        };
        let r = cx.walk_turtle(walk);
        if self.list.begin(cx, Walk::abs_rect(r)).is_err() {
            return DrawStep::done();
        }
        let tail = if self.activity_at.is_some() {
            let now = chrono::Utc::now();
            crate::common::clock::register_relative_time(
                cx,
                r,
                self.activity_at,
                now.timestamp_millis(),
            );
            let time = time_ago(self.activity_at, now);
            if !time.is_empty() && self.spans.iter().any(|span| !span.text.is_empty()) {
                format!("\u{a0}· {time}")
            } else {
                time
            }
        } else {
            String::new()
        };
        // Opens the box batch before any text so marks paint under their glyphs.
        self.painter
            .capture_box(cx, r, Vec4::default(), Vec4::default(), 0.0, 0.0);
        let spec = TextSpec::new(Font::Regular, t.ui_size(self.size), p.foreground);
        let tail_w = if tail.is_empty() {
            0.0
        } else {
            self.painter.measure(cx, spec, &tail).x
        };
        let (tail_w, tail) = if tail_w > r.size.x * 0.6 {
            (0.0, String::new())
        } else {
            (tail_w, tail)
        };
        let limit = r.pos.x + (r.size.x - tail_w).max(0.0);
        let mut x = r.pos.x;
        let spans = std::mem::take(&mut self.spans);
        'spans: for span in &spans {
            let chars: Vec<char> = span.text.chars().collect();
            let mut chunks: Vec<(String, bool)> = Vec::new();
            let mut cursor = 0usize;
            for &(start, length) in &span.marks {
                let start = start.max(cursor).min(chars.len());
                let end = (start + length).min(chars.len());
                if end <= start {
                    continue;
                }
                if start > cursor {
                    chunks.push((chars[cursor..start].iter().collect(), false));
                }
                chunks.push((chars[start..end].iter().collect(), true));
                cursor = end;
            }
            if cursor < chars.len() {
                chunks.push((chars[cursor..].iter().collect(), false));
            }
            for (text, marked) in chunks {
                let color = if marked || !span.muted {
                    p.foreground
                } else {
                    p.muted
                };
                let spec = TextSpec { color, ..spec };
                let room = limit - x;
                let width = self.painter.measure(cx, spec, &text).x;
                let shown = if width <= room + 0.5 {
                    text
                } else {
                    self.painter.fit(cx, spec, &text, room.max(0.0))
                };
                let shown_w = self.painter.measure(cx, spec, &shown).x;
                if marked {
                    let height = self.painter.line_height(cx, spec);
                    self.painter.fill(
                        cx,
                        rect(x, r.pos.y + (r.size.y - height) * 0.5, shown_w, height),
                        p.surface3,
                        0.0,
                    );
                }
                self.painter.text_in(
                    cx,
                    rect(x, r.pos.y, shown_w + 1.0, r.size.y),
                    spec,
                    &shown,
                    0.0,
                );
                x += shown_w;
                if width > room + 0.5 {
                    break 'spans;
                }
            }
        }
        self.spans = spans;
        if !tail.is_empty() {
            self.painter.text_in(
                cx,
                rect(x, r.pos.y, tail_w + 1.0, r.size.y),
                TextSpec {
                    color: p.muted,
                    ..spec
                },
                &tail,
                0.0,
            );
        }
        self.list.end(cx);
        DrawStep::done()
    }
}

impl WaMatchTextRef {
    fn set_line_height(&self, cx: &mut Cx, height: f64) {
        if let Some(mut inner) = self.borrow_mut()
            && inner.line_height != height
        {
            inner.line_height = height;
            inner.redraw(cx);
        }
    }

    fn set(&self, cx: &mut Cx, spans: Vec<MatchSpan>, activity_at: Option<i64>) {
        if let Some(mut inner) = self.borrow_mut()
            && (inner.spans != spans || inner.activity_at != activity_at)
        {
            inner.spans = spans;
            inner.activity_at = activity_at;
            inner.redraw(cx);
        }
    }
}

/// The material file icon (Files feature textures) for a file row.
#[derive(Live, LiveHook, Widget)]
pub struct WaFileIcon {
    #[rust(DrawList2d::new(cx))]
    list: DrawList2d,
    #[live]
    #[redraw]
    image: DrawFilesImage,
    #[walk]
    walk: Walk,
    #[visible]
    #[live(true)]
    visible: bool,
    #[rust]
    name: String,
    #[rust]
    pending: bool,
}

impl Widget for WaFileIcon {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        if !self.visible {
            return DrawStep::done();
        }
        let r = cx.walk_turtle(walk);
        if self.list.begin(cx, Walk::abs_rect(r)).is_err() {
            return DrawStep::done();
        }
        let name = self.name.clone();
        self.pending = !crate::features::files::draw_file_icon(cx, &mut self.image, r, &name);
        self.list.end(cx);
        DrawStep::done()
    }
}

impl WaFileIconRef {
    fn refresh_pending(&self, cx: &mut Cx) {
        if let Some(inner) = self.borrow()
            && inner.pending
        {
            inner.list.redraw(cx);
        }
    }

    pub fn set_name(&self, cx: &mut Cx, name: &str) {
        if let Some(mut inner) = self.borrow_mut()
            && inner.name != name
        {
            inner.name = name.to_owned();
            inner.pending = true;
            inner.redraw(cx);
        }
    }
}

/// Original `ShortcutBadge`: the OS-formatted shortcut as small muted text on a half-opacity
/// surface3, 4/2 insets, 6px radius.
#[derive(Live, LiveHook, Widget)]
pub struct WaShortcutBadge {
    #[redraw]
    #[live]
    painter: Painter,
    #[walk]
    walk: Walk,
    #[rust]
    label: String,
}

impl Widget for WaShortcutBadge {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let p = crate::theme::current_palette();
        let t = crate::theme::current_typography();
        let spec = TextSpec::new(Font::Regular, t.ui_size(12.0), p.muted);
        // A multi-step chord is a row of chips 4px apart.
        let steps: Vec<String> = self.label.split_whitespace().map(str::to_owned).collect();
        let sizes: Vec<DVec2> = steps
            .iter()
            .map(|step| self.painter.measure(cx, spec, step))
            .collect();
        let height = sizes.iter().map(|s| s.y).fold(0.0, f64::max) + 4.0;
        let width = sizes.iter().map(|s| s.x + 8.0).sum::<f64>()
            + 4.0 * steps.len().saturating_sub(1) as f64;
        let walk = Walk {
            width: Size::Fixed(width),
            height: Size::Fixed(height),
            ..walk
        };
        let r = cx.walk_turtle(walk);
        let fill = crate::theme::with_alpha(p.surface3, p.surface3.w * 0.5);
        let mut x = r.pos.x;
        for (step, size) in steps.iter().zip(&sizes) {
            let chip = rect(x, r.pos.y, size.x + 8.0, height);
            self.painter.fill(cx, chip, fill, 6.0);
            self.painter.text_in(cx, chip, spec, step, 0.5);
            x += size.x + 12.0;
        }
        DrawStep::done()
    }
}

impl WaShortcutBadgeRef {
    pub fn set_label(&self, cx: &mut Cx, label: &str) {
        if let Some(mut inner) = self.borrow_mut()
            && inner.label != label
        {
            inner.label = label.to_owned();
            inner.redraw(cx);
        }
    }
}

/// Listed sessions: not archived and top level.
fn listed_agent(agent: &Value) -> bool {
    !crate::shell::hosts::is_archived(agent)
        && agent["internal"] != true
        && crate::shell::hosts::parent_agent_id(agent).is_empty()
}

fn sessions<'a>(
    state: &'a psess_gui_core::CoreState,
    hosts: &'a [host::Host<'a>],
) -> impl Iterator<Item = results::Session<'a>> + 'a {
    let show_host = hosts.len() > 1;
    hosts.iter().enumerate().flat_map(move |(index, host)| {
        let server = host.id();
        let label = show_host.then(|| crate::common::host_display_name(host.raw()));
        state
            .directory(host.raw())
            .into_iter()
            .flat_map(|directory| directory.agents.indexed())
            .filter_map(move |(slot, entry)| {
                let agent = agent_of(entry);
                listed_agent(agent).then_some(results::Session {
                    order: (index, slot),
                    server,
                    label,
                    agent,
                })
            })
    })
}

fn active_position(projection: &Projection, active: Option<&str>) -> Option<usize> {
    let active = active?;
    projection
        .rows
        .iter()
        .position(|row| row_id(row) == Some(active))
}

/// Follow the best match until the user moves the highlight. Preserve that identity
/// across both late search results and activity moving sessions within their section.
fn reconcile_active(
    projection: &Projection,
    old_position: Option<usize>,
    active: &mut Option<String>,
    moved: &mut bool,
    reveal: &mut bool,
) {
    if *moved && let Some(position) = active_position(projection, active.as_deref()) {
        *reveal |= old_position != Some(position);
        return;
    }
    let first = projection
        .selectable
        .first()
        .and_then(|&i| row_id(&projection.rows[i]));
    if first != active.as_deref() {
        *active = first.map(str::to_owned);
    }
    *moved = false;
}

/// Session recency is the only change that can be patched without rebuilding the list.
/// Keep the affected interval even on a later cache miss: some rows may have moved.
#[derive(Default)]
struct RecencyChange {
    dirty: std::ops::Range<usize>,
    rebuild: bool,
}

fn refresh_sessions(
    directories: &mut SessionDirectories,
    state: &psess_gui_core::CoreState,
    projection: &mut Projection,
    recent: bool,
) -> RecencyChange {
    let mut change = RecencyChange::default();
    let hosts = crate::common::json::array(state, "hosts");
    let compatible = directories.refresh(state, |index, slot, agent| {
        if change.rebuild || !listed_agent(agent) {
            return;
        }
        let host = &hosts[index];
        let session = results::Session {
            order: (index, slot),
            server: str_of(host, "serverId"),
            label: (hosts.len() > 1).then(|| crate::common::host_display_name(host)),
            agent,
        };
        match projection.refresh_session(session, recent) {
            Some(range) if !range.is_empty() => {
                if change.dirty.is_empty() {
                    change.dirty = range;
                } else {
                    change.dirty.start = change.dirty.start.min(range.start);
                    change.dirty.end = change.dirty.end.max(range.end);
                }
            }
            Some(_) => {}
            None => change.rebuild = true,
        }
    });
    change.rebuild |= !compatible;
    change
}

fn same_row(a: &ListRow, b: &ListRow) -> bool {
    match (a, b) {
        (
            ListRow::Section {
                title: a,
                divider: ad,
            },
            ListRow::Section {
                title: b,
                divider: bd,
            },
        ) => a == b && ad == bd,
        (ListRow::Result(a), ListRow::Result(b)) => {
            let icon = match (&a.icon, &b.icon) {
                (Icon::None, Icon::None) => true,
                (Icon::Glyph(a), Icon::Glyph(b)) => a == b,
                (Icon::File(a), Icon::File(b)) => a == b,
                (
                    Icon::Provider {
                        provider: a,
                        bucket: ab,
                    },
                    Icon::Provider {
                        provider: b,
                        bucket: bb,
                    },
                ) => a == b && ab == bb,
                _ => false,
            };
            a.id == b.id
                && a.kind == b.kind
                && a.title == b.title
                && a.subtitle == b.subtitle
                && a.shortcut == b.shortcut
                && a.activity_at == b.activity_at
                && icon
        }
        _ => false,
    }
}

impl CommandCenterPanel {
    /// The content root as a handle (the deref `View` is not `Clone`).
    fn root(&self) -> WidgetRef {
        self.view.widget(id!(wa_root))
    }

    fn target(ctx: &UiContext) -> Option<PanelTarget> {
        ctx.layout.selected_target().cloned()
    }

    fn refresh_file_icons(&self, cx: &mut Cx) {
        let Some(projection) = &self.projection else {
            return;
        };
        let list = self.view.portal_list(id!(list));
        for (index, row) in projection.rows.iter().enumerate() {
            if matches!(row, ListRow::Result(result) if result.kind == Kind::File)
                && let Some((_, item)) = list.get_item(index)
            {
                item.wa_file_icon(id!(file)).refresh_pending(cx);
            }
        }
    }

    /// Never activate a previous query's file while a new search is pending.
    fn sync_file_search(&mut self, cx: &mut Cx, ctx: &UiContext) {
        let target = ctx.layout.selected_target();
        let enabled = self.filter == Filter::Files
            || (self.filter == Filter::All && !self.query.trim().is_empty());
        let request = target
            .filter(|t| enabled && !t.server_id.is_empty() && !t.cwd.is_empty())
            .map(|t| {
                format!(
                    "{}\u{0}{}\u{0}{}\u{0}{}",
                    t.server_id, t.workspace_id, t.cwd, self.query
                )
            });
        if request == self.file_request {
            return;
        }
        cx.stop_timer(self.file_timer);
        self.file_timer = Timer::default();
        self.file_generation += 1;
        self.file_request = request;
        self.file_entries.clear();
        self.file_error = None;
        self.pending_search = None;
        self.file_loading = self.file_request.is_some();
        if !self.file_loading {
            return;
        }
        let target = target.expect("source requires a target");
        self.pending_search = Some((
            self.file_generation,
            target.server_id.clone(),
            target.cwd.clone(),
            self.query.clone(),
        ));
        self.file_timer = cx.start_timeout(if self.query.trim().is_empty() {
            0.0
        } else {
            0.1
        });
    }

    fn run_file_search(&mut self, ctx: &UiContext) {
        let Some((generation, host_id, cwd, query)) = self.pending_search.take() else {
            return;
        };
        if generation != self.file_generation {
            return;
        }
        self.pending.send(
            &ctx.core,
            &host_id,
            "directory_suggestions_request",
            json!({ "query": query, "cwd": cwd, "includeFiles": true, "includeDirectories": false, "matchMode": "fuzzy", "limit": 100 }),
            Req::Files { generation },
        );
    }

    fn handle_core(&mut self, cx: &mut Cx, ctx: &mut UiContext) {
        ctx.effects.append(&mut self.pending_effects);
        let mut changed = self.open && self.models.handle(ctx);
        for (req, result) in self.pending.take_raw(&ctx.events) {
            let Req::Files { generation } = req;
            if !self.open || generation != self.file_generation {
                continue;
            }
            self.file_loading = false;
            match result {
                Ok(body) => {
                    let error = str_of(&body, "error");
                    if error.is_empty() {
                        self.file_error = None;
                        self.file_entries = array_of(&body, "entries")
                            .iter()
                            .filter(|e| {
                                e.get("kind")
                                    .is_none_or(|k| k.is_null() || k.as_str() == Some("file"))
                            })
                            .map(|e| results::describe_file_path(str_of(e, "path")))
                            .collect();
                    } else {
                        self.file_entries.clear();
                        self.file_error = Some(error.to_owned());
                    }
                }
                Err(error) => {
                    self.file_entries.clear();
                    self.file_error = Some(error.to_string());
                }
            }
            changed = true;
        }
        // The palette presents directory/session facts, host availability and
        // shortcut preferences, not drafts, terminals, logs or arbitrary RPCs.
        let delta = &ctx.state_delta;
        let relevant = delta.sections.contains("preferences")
            || delta.sections.contains("hostSet")
            || !delta.hosts.is_empty()
            || !delta.directories.is_empty()
            || ctx.events.iter().any(|event| {
                matches!(
                    event,
                    psess_gui_core::CoreEvent::Connected { .. }
                        | psess_gui_core::CoreEvent::Disconnected { .. }
                )
            });
        if self.open && (changed || relevant) {
            self.present(cx, ctx);
            self.view.widget(id!(list)).redraw(cx);
        } else if self.open
            && !delta.agent_activity.is_empty()
            && self.recency_timer.is_empty()
            && self
                .projection
                .as_ref()
                .is_some_and(Projection::has_sessions)
        {
            // A single leading deadline, not a debounce that starves during a stream.
            self.recency_timer = cx.start_timeout(crate::shell::RECENCY_INTERVAL);
        }
    }

    fn refresh_recency(&mut self, cx: &mut Cx, ctx: &UiContext) {
        let Some(projection) = self.projection.as_mut() else {
            return;
        };
        let recent = self.filter == Filter::All && self.query.trim().is_empty();
        let old_position = if self.moved {
            active_position(projection, self.active_id.as_deref())
        } else {
            None
        };
        let RecencyChange { mut dirty, rebuild } = refresh_sessions(
            &mut self.session_directories,
            &ctx.state,
            projection,
            recent,
        );
        let list = self.view.portal_list(id!(list));
        if rebuild {
            // An earlier visit may already have moved rows. Reconcile against the
            // selection's original position even when the cached order was discarded.
            self.present(cx, ctx);
            if self.moved
                && let Some(projection) = &self.projection
            {
                self.reveal_pending |=
                    old_position != active_position(projection, self.active_id.as_deref());
            }
        } else if dirty.is_empty() {
            return;
        } else {
            reconcile_active(
                projection,
                old_position,
                &mut self.active_id,
                &mut self.moved,
                &mut self.reveal_pending,
            );
            if old_position.is_some()
                && !self.moved
                && let Some(&first) = projection.selectable.first()
            {
                dirty.start = dirty.start.min(first);
            }
        }
        for index in dirty {
            if let Some((_, item)) = list.get_item(index) {
                item.redraw(cx);
            }
        }
        list.redraw(cx);
    }

    fn shortcut(ctx: &UiContext, help_id: &str) -> String {
        if host::is_mobile() {
            return String::new();
        }
        crate::common::shortcut_label(ctx, help_id).unwrap_or_default()
    }

    /// Root and selected-session actions in registry order.
    fn contributions(&self, ctx: &UiContext) -> Vec<Contribution> {
        let compact = self.compact;
        let shortcuts = !host::is_mobile() && !compact;
        let shortcut = |id: &str| {
            if shortcuts {
                Self::shortcut(ctx, id)
            } else {
                String::new()
            }
        };
        let selected = Self::target(ctx);
        let hosts = host::hosts(&ctx.state);
        let host_id = selected
            .as_ref()
            .map(|t| t.server_id.clone())
            .or_else(|| hosts.first().map(|h| h.id().to_owned()));
        let section = t("shell.commandCenter.actions");
        let root = |id: &str,
                    rank: i64,
                    title: String,
                    icon: &'static str,
                    keywords: &[&str],
                    run: Run,
                    query_only: bool,
                    shortcut_id: &str| Contribution {
            id: format!("root:{id}"),
            group: "actions".into(),
            group_rank: 0,
            rank,
            keywords: keywords.iter().map(|k| k.to_string()).collect(),
            query_only,
            title,
            section_title: section.clone(),
            icon,
            shortcut: if shortcut_id.is_empty() {
                String::new()
            } else {
                shortcut(shortcut_id)
            },
            run,
        };
        let command = |action: &str, args: Value| Run::Command(action.to_owned(), args);
        let mut out = Vec::new();
        if let Some(host_id) = &host_id {
            let target = PanelTarget::new("new_tab", host_id, "", "")
                .with_id(new_id())
                .with_data(json!({ "addProject": true }));
            out.push(root(
                "add-project",
                0,
                t("shell.commandCenter.addProject"),
                "folder-plus",
                &[
                    "open",
                    "project",
                    "folder",
                    "repo",
                    "프로젝트",
                    "폴더",
                    "열기",
                    "저장소",
                ],
                Run::Effect(UiEffect::OpenTab {
                    target,
                    placement: TabPlacement::Main,
                }),
                true,
                "",
            ));
        }
        out.push(root(
            "new-session",
            1,
            t("sessionNavigation.newSession"),
            "plus",
            // "agent"/"workspace" keep the retired "New agent"/"New workspace" findable.
            &[
                "new",
                "session",
                "chat",
                "agent",
                "workspace",
                "새",
                "세션",
                "에이전트",
                "워크스페이스",
            ],
            command("agent.new", Value::Null),
            false,
            "new-agent",
        ));
        if let Some(effect) = next_attention(&ctx.state, &hosts, selected.as_ref()) {
            out.push(root(
                "next-attention",
                3,
                t("shell.commandCenter.nextAttention"),
                "bell-ring",
                &[
                    "next",
                    "attention",
                    "input",
                    "permission",
                    "waiting",
                    "needs",
                    "다음",
                    "입력",
                    "권한",
                    "대기",
                    "확인",
                ],
                Run::Effect(effect),
                false,
                "next-attention",
            ));
        }
        if let Some(host_id) = &host_id {
            out.push(root(
                "import-session",
                2,
                t("importSession.title"),
                "import",
                &[
                    "import",
                    "session",
                    "terminal",
                    "가져오기",
                    "세션",
                    "터미널",
                ],
                command("session.import", json!({ "serverId": host_id })),
                false,
                "",
            ));
            out.push(root(
                "history",
                4,
                t("sidebar.sections.sessions"),
                "history",
                &["history", "sessions", "recent", "기록", "세션", "최근"],
                Run::Effect(UiEffect::Navigate(crate::common::Route::Sessions {
                    host_id: None,
                })),
                false,
                "",
            ));
        }
        out.push(root(
            "activity-inbox",
            4,
            t("work.inbox"),
            "bell",
            &[
                "activity",
                "tasks",
                "inbox",
                "permissions",
                "작업함",
                "승인",
                "백그라운드",
            ],
            command("activity.inbox", json!({})),
            false,
            "",
        ));
        out.push(root(
            "alert-history",
            4,
            t("work.alerts"),
            "history",
            &["notifications", "alerts", "알림", "이력"],
            command("notifications.history", json!({})),
            true,
            "",
        ));
        if selected
            .as_ref()
            .is_some_and(|t| !t.server_id.is_empty() && !t.cwd.is_empty())
        {
            out.push(root(
                "search-files",
                2,
                t("settings.shortcuts.help.searchFiles"),
                "search",
                &["files", "file", "파일"],
                Run::Filter(Filter::Files),
                true,
                "search-files",
            ));
        }
        if selected.as_ref().is_some_and(models::eligible) {
            out.push(root(
                "select-model",
                2,
                t("modelSelector.selectModel"),
                "bot",
                &["models", "switch model", "모델", "전환"],
                Run::Filter(Filter::Models),
                false,
                "",
            ));
        }
        if let Some(session) = selected.as_ref().filter(|target| {
            target.kind == "agent" && target.id.as_deref().is_some_and(|id| !id.is_empty())
        }) {
            out.push(root(
                "session-tools",
                4,
                t("work.tools"),
                "blocks",
                &["tools", "도구"],
                command(
                    "session.tools",
                    json!({"serverId":session.server_id,"agentId":session.id}),
                ),
                false,
                "",
            ));
            if self.filter == Filter::Tools
                || (self.filter == Filter::All && !self.query.trim().is_empty())
            {
                use crate::shell::sheets::desk;
                let tools = t("work.tools");
                let tab_key = session.key();
                for (rank, (area, icon)) in desk::tools(&ctx.state, session).enumerate() {
                    let mut keywords =
                        vec![area.into(), tools.clone(), "tools".into(), "도구".into()];
                    let aliases: &[&str] = match area {
                        "overview" => &["dashboard", "대시보드"],
                        "missions" => &[
                            "mission",
                            "board",
                            "plan",
                            "replan",
                            "계획",
                            "작업 보드",
                            "미션",
                            "재설계",
                        ],
                        "workhome" => &["home", "pin", "filter", "작업 홈", "고정", "필터"],
                        "simulation" => &["preflight", "forecast", "비용", "예측", "시뮬레이션"],
                        "expansion" => &["scope", "request", "추가 파일", "권한", "범위"],
                        "recovery" => &["checkpoint", "replay", "복구", "부분 재실행"],
                        "proof" => &["evidence", "criteria", "요구사항", "완료 증거"],
                        "symbols" => &["lsp", "definition", "references", "호출", "타입", "정의"],
                        "selection" => &["affected tests", "minimal", "테스트 추천", "영향"],
                        "regression" => &["blame", "cause", "회귀", "원인"],
                        "visual" => &["screenshot", "layout", "스크린샷", "화면 비교"],
                        "rules" => &["config.yml", "omp", "policy", "설정", "규칙", "추천"],
                        "models" => &["usage", "fallback", "quota", "비용", "대체 모델"],
                        "checks" => &["test", "rerun", "테스트", "재실행"],
                        "verification" => {
                            &["ci", "matrix", "verify", "최종 검증", "자동 수정", "분산"]
                        }
                        "changes" => &["hunk", "revert", "partial commit", "되돌리기", "부분 커밋"],
                        "impact" => &["diagnosis", "review", "오류", "영향 분석"],
                        "constellation" => &[
                            "side question",
                            "agent graph",
                            "context",
                            "독립 질문",
                            "관계도",
                        ],
                        "knowledge" => &["search", "semantic", "지식", "의미 검색"],
                        "field" => &[
                            "mobile",
                            "preview",
                            "continuity",
                            "지휘",
                            "기기 간",
                            "미리보기",
                        ],
                        "devices" => &["android", "ios", "qa", "실기기"],
                        "upkeep" => &["schedule", "maintenance", "유지보수"],
                        "decisions" => &["debate", "토론", "비교", "goal"],
                        "review" => &["검토", "리뷰"],
                        "handoff" => &["인계"],
                        "workflows" => &["워크플로"],
                        "teams" => &["팀"],
                        "extensions" => &["확장"],
                        _ => &[],
                    };
                    keywords.extend(aliases.iter().map(|s| s.to_string()));
                    out.push(Contribution {
                        id: format!("desk:{area}"),
                        group: "tools".into(),
                        group_rank: 1,
                        rank: rank as i64,
                        keywords,
                        query_only: true,
                        title: desk::label(area),
                        section_title: tools.clone(),
                        icon,
                        shortcut: String::new(),
                        run: command(
                            "session.desk",
                            json!({
                                "area": area, "tabKey": tab_key, "cwd": session.cwd,
                            }),
                        ),
                    });
                }
            }
        }
        out.push(root(
            "schedules",
            5,
            t("sidebar.sections.schedules"),
            "calendar-clock",
            &[
                "schedules",
                "scheduled",
                "automation",
                "recurring",
                "일정",
                "예약",
                "자동화",
                "반복",
            ],
            Run::Effect(UiEffect::Navigate(crate::common::Route::Schedules {
                host_id: host_id.clone().unwrap_or_default(),
            })),
            false,
            "",
        ));
        out.push(root(
            "settings",
            6,
            t("sidebar.actions.settings"),
            "settings",
            &[
                "settings",
                "preferences",
                "config",
                "configuration",
                "설정",
                "환경설정",
                "구성",
            ],
            command("settings.toggle", Value::Null),
            false,
            "toggle-settings",
        ));
        if !host::is_mobile() {
            out.push(root(
                "keyboard-shortcuts",
                7,
                t("sidebar.help.shortcuts"),
                "keyboard",
                &[
                    "keyboard",
                    "shortcuts",
                    "keys",
                    "hotkeys",
                    "단축키",
                    "키보드",
                ],
                command("shortcuts.dialog.toggle", Value::Null),
                false,
                "show-shortcuts",
            ));
        }
        out.push(root(
            "cycle-theme",
            9,
            t("settings.shortcuts.help.cycleTheme"),
            "sun-moon",
            &[
                "theme",
                "dark",
                "light",
                "appearance",
                "mode",
                "테마",
                "다크",
                "라이트",
                "모양",
            ],
            command("theme.cycle", Value::Null),
            false,
            "cycle-theme",
        ));
        out.push(root(
            "add-host",
            10,
            t("settings.addHost"),
            "server",
            &[
                "add",
                "host",
                "connect",
                "daemon",
                "connection",
                "호스트",
                "추가",
                "연결",
                "데몬",
            ],
            Run::Effect(UiEffect::OpenHostDialog),
            false,
            "",
        ));
        if !host::is_mobile()
            && let Some(host_id) = &host_id
        {
            out.push(root(
                "pair-device",
                11,
                t("openProject.tiles.pairDevice.title"),
                "smartphone",
                &[
                    "pair",
                    "device",
                    "phone",
                    "mobile",
                    "qr",
                    "페어링",
                    "기기",
                    "휴대폰",
                    "모바일",
                ],
                Run::Effect(UiEffect::OpenHostPairing {
                    host_id: host_id.clone(),
                }),
                false,
                "",
            ));
        }
        if matches!(self.filter, Filter::All | Filter::Settings) {
            out.extend(settings_pages(host_id.as_deref()));
        }
        out.push(root(
            "toggle-left-sidebar",
            8,
            t("settings.shortcuts.help.toggleLeftSidebar"),
            "panel-left",
            &[
                "toggle",
                "sidebar",
                "left",
                "panel",
                "sessions",
                "directories",
                "workspaces",
                "사이드바",
                "토글",
            ],
            command("sidebar.toggle.left", Value::Null),
            true,
            "toggle-left-sidebar",
        ));
        if matches!(self.filter, Filter::All | Filter::Commands) {
            out.extend(self.session_contributions(ctx, &shortcut));
        }
        if self.filter != Filter::All {
            out.retain(|entry| match self.filter {
                Filter::Commands => matches!(entry.group.as_str(), "actions" | "session"),
                Filter::Settings => entry.group == "settings",
                Filter::Tools => entry.group == "tools" || entry.id == "root:session-tools",
                _ => false,
            });
            for entry in &mut out {
                entry.query_only = false;
            }
        }
        out.sort_by(results::compare_contributions);
        out
    }

    /// Actions scoped to the selected session's directory and the global pane tabs.
    fn session_contributions(
        &self,
        ctx: &UiContext,
        shortcut: &dyn Fn(&str) -> String,
    ) -> Vec<Contribution> {
        let Some(target) =
            Self::target(ctx).filter(|t| !t.server_id.is_empty() && !t.cwd.is_empty())
        else {
            return Vec::new();
        };
        let host = host::host(&ctx.state, &target.server_id);
        let workspace = if target.workspace_id.is_empty() {
            None
        } else {
            host.and_then(|h| h.workspace(&target.workspace_id))
                .cloned()
        };
        let section = t("shell.menu.sessionActions");
        let can_split = !host::is_mobile() && !self.compact;
        let is_git = workspace.as_ref().is_some_and(|w| {
            w.get("gitRuntime").is_some_and(|g| !g.is_null()) || str_of(w, "projectKind") == "git"
        });
        let branch = workspace
            .as_ref()
            .map(|w| {
                str_of(object_of(w, "gitRuntime"), "currentBranch")
                    .trim()
                    .to_owned()
            })
            .unwrap_or_default();
        let pane = ctx
            .layout
            .panes
            .iter()
            .find(|p| p.id == ctx.layout.focused_pane);
        let tab_keys: Vec<String> = pane.map(|p| p.tabs.clone()).unwrap_or_default();
        let tab_index = pane
            .and_then(|p| p.selected.as_ref())
            .and_then(|s| tab_keys.iter().position(|k| k == s));
        let item = |id: &str,
                    rank: i64,
                    title: String,
                    icon: &'static str,
                    keywords: Vec<String>,
                    run: Run,
                    query_only: bool,
                    shortcut_id: &str| Contribution {
            id: format!("session:{id}"),
            group: "session".into(),
            group_rank: -1,
            rank,
            keywords,
            query_only,
            title,
            section_title: section.clone(),
            icon,
            shortcut: if shortcut_id.is_empty() {
                String::new()
            } else {
                shortcut(shortcut_id)
            },
            run,
        };
        let kw = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        let command = |action: &str, args: Value| Run::Command(action.to_owned(), args);
        let open = |key: &str| ta("shell.commandCenter.open", &[("name", &t(key))]);
        let copied = t("common.states.copied");
        let path = target.cwd.clone();
        let mut out = Vec::new();
        for (delta, help, icon) in [
            (-1, "session-prev", "arrow-left"),
            (1, "session-next", "arrow-right"),
        ] {
            out.push(item(
                help,
                27 + delta,
                crate::shell::shortcuts::help_label(help, help),
                icon,
                kw(&["session", "switch", "navigate", "세션"]),
                command("session.navigate.relative", json!({ "delta": delta })),
                true,
                help,
            ));
        }
        if target.kind == "agent"
            && let Some(id) = target.id.as_deref()
        {
            // Use the owning conversation's live menu facts and labels. Don't
            // expose destructive actions as the default result of a text match.
            let tab_key = target.key();
            for (action, label) in
                crate::features::timeline::conversation_actions(&target.server_id, id)
            {
                let (icon, words, help) = match action.as_str() {
                    "find" => ("search", "find search", "find-in-conversation"),
                    "outline" => ("list-filter", "outline", ""),
                    "tools" => ("blocks", "expand collapse tool calls", ""),
                    "sync" => ("refresh-cw", "sync history", ""),
                    "rename" => ("pencil", "rename title", ""),
                    "fork" => ("git-branch", "fork branch", ""),
                    "usage" => ("activity", "usage tokens", ""),
                    _ => continue,
                };
                out.push(item(
                    &format!("conversation:{action}"),
                    28,
                    label,
                    icon,
                    kw(&[words, "session", "conversation", "대화", "세션"]),
                    command(
                        "command-center.conversation",
                        json!({
                            "tabKey": tab_key, "cwd": target.cwd, "action": action,
                        }),
                    ),
                    true,
                    help,
                ));
            }
        }
        if !target.workspace_id.is_empty() {
            out.push(item(
                "tab:new-terminal",
                2,
                t("workspace.tabs.actions.newTerminal"),
                "square-terminal",
                kw(&["terminal", "shell", "console"]),
                command("workspace.terminal.new", Value::Null),
                true,
                "workspace-terminal-new",
            ));
        }
        if is_git {
            out.push(item(
                "tab:open:commit",
                4,
                open("workspace.git.commit.title"),
                "git-commit-horizontal",
                kw(&["open", "git", "commit", "files"]),
                command("workspace.tab.target.gitCommit", Value::Null),
                true,
                "",
            ));
            if host.is_some_and(|h| h.supports("gitLog")) {
                out.push(item(
                    "tab:open:git-log",
                    3,
                    t("workspace.git.log.open"),
                    "git-graph",
                    kw(&[
                        "open",
                        "git",
                        "log",
                        "history",
                        "graph",
                        "branches",
                        "commits",
                        "dashboard",
                        "깃",
                        "로그",
                        "커밋",
                        "브랜치",
                        "그래프",
                    ]),
                    command("workspace.tab.target.gitLog", Value::Null),
                    false,
                    "",
                ));
            }
        }
        out.push(item(
            "tab:open:files",
            5,
            open("workspace.tabs.actions.files"),
            "files",
            kw(&["open", "files", "tab", "supporting"]),
            command("workspace.tab.target.files", Value::Null),
            true,
            "",
        ));
        if !tab_keys.is_empty() {
            out.push(item(
                "tab:previous",
                30,
                t("settings.shortcuts.help.previousTab"),
                "arrow-left",
                kw(&["tab", "previous", "switch", "navigate"]),
                command("workspace.tab.navigate.relative", json!({ "delta": -1 })),
                true,
                "workspace-tab-prev",
            ));
            out.push(item(
                "tab:next",
                31,
                t("settings.shortcuts.help.nextTab"),
                "arrow-right",
                kw(&["tab", "next", "switch", "navigate"]),
                command("workspace.tab.navigate.relative", json!({ "delta": 1 })),
                true,
                "workspace-tab-next",
            ));
            out.push(item(
                "tab:close-current",
                32,
                t("settings.shortcuts.help.closeCurrentTab"),
                "x",
                kw(&["tab", "close", "current"]),
                command("workspace.tab.close.current", Value::Null),
                true,
                "workspace-tab-close-current",
            ));
            if (target.kind == "agent" || target.kind == "terminal")
                && target.id.as_deref().is_some_and(|id| !id.is_empty())
            {
                let key = if target.kind == "agent" {
                    "shell.commandCenter.copySessionId"
                } else {
                    "workspace.tabs.menu.copyTerminalId"
                };
                let effect = UiEffect::CopyText {
                    text: target.id.clone().unwrap_or_default(),
                    toast: Some(copied.clone()),
                };
                out.push(item(
                    "tab:copy-id",
                    34,
                    t(key),
                    "copy",
                    kw(&["tab", "copy", "id", "session", "agent", "세션", "에이전트"]),
                    Run::Effect(effect),
                    true,
                    "",
                ));
            }
            if target.kind == "agent" && target.id.as_deref().is_some_and(|id| !id.is_empty()) {
                out.push(item(
                    "tab:reload-current",
                    35,
                    t("shell.commandCenter.restartSession"),
                    "rotate-cw",
                    kw(&[
                        "tab",
                        "session",
                        "agent",
                        "reload",
                        "restart",
                        "rerun",
                        "세션",
                        "재실행",
                    ]),
                    command("workspace.tab.reload-current", Value::Null),
                    true,
                    "",
                ));
            }
            if target.kind == "file" {
                let file =
                    str_or(&target.data, "path", target.id.as_deref().unwrap_or("")).to_owned();
                let effect = UiEffect::CopyText {
                    text: file,
                    toast: Some(copied.clone()),
                };
                out.push(item(
                    "tab:copy-file-path",
                    37,
                    t("workspace.tabs.menu.copyFilePath"),
                    "copy",
                    kw(&["tab", "file", "copy", "path"]),
                    Run::Effect(effect),
                    true,
                    "",
                ));
            }
            if tab_index.is_some_and(|i| i > 0) {
                out.push(item(
                    "tab:close-left",
                    38,
                    t("workspace.tabs.menu.closeLeft"),
                    "x",
                    kw(&["tab", "close", "left"]),
                    command("workspace.tab.close-left", Value::Null),
                    true,
                    "",
                ));
            }
            if tab_index.is_some_and(|i| i + 1 < tab_keys.len()) {
                out.push(item(
                    "tab:close-right",
                    39,
                    t("workspace.tabs.menu.closeRight"),
                    "x",
                    kw(&["tab", "close", "right"]),
                    command("workspace.tab.close-right", Value::Null),
                    true,
                    "",
                ));
            }
            if tab_keys.len() > 1 {
                out.push(item(
                    "tab:close-others",
                    40,
                    t("workspace.tabs.menu.closeOthers"),
                    "x",
                    kw(&["tab", "close", "others"]),
                    command("workspace.tab.close-others", Value::Null),
                    true,
                    "",
                ));
            }
        }
        if can_split {
            out.push(item(
                "pane:split-right",
                50,
                t("workspace.tabs.actions.splitRight"),
                "columns-2",
                kw(&["split", "pane", "vertical"]),
                command("workspace.pane.split.right", Value::Null),
                true,
                "workspace-pane-split-right",
            ));
            out.push(item(
                "pane:split-down",
                51,
                t("workspace.tabs.actions.splitDown"),
                "rows-2",
                kw(&["split", "pane", "horizontal"]),
                command("workspace.pane.split.down", Value::Null),
                true,
                "workspace-pane-split-down",
            ));
            for (index, direction) in ["left", "right", "up", "down"].iter().enumerate() {
                let capital = format!("{}{}", direction[..1].to_uppercase(), &direction[1..]);
                out.push(item(
                    &format!("pane:focus-{direction}"),
                    52 + index as i64,
                    t(&format!("settings.shortcuts.help.focusPane{capital}")),
                    "focus",
                    kw(&["pane", "focus", direction]),
                    command(&format!("workspace.pane.focus.{direction}"), Value::Null),
                    true,
                    "",
                ));
            }
            for (index, direction) in ["left", "right", "up", "down"].iter().enumerate() {
                let capital = format!("{}{}", direction[..1].to_uppercase(), &direction[1..]);
                out.push(item(
                    &format!("pane:move-tab-{direction}"),
                    56 + index as i64,
                    t(&format!("settings.shortcuts.help.moveTab{capital}")),
                    "move",
                    kw(&["pane", "tab", "move", direction]),
                    command(&format!("workspace.pane.move-tab.{direction}"), Value::Null),
                    true,
                    "",
                ));
            }
            out.push(item(
                "pane:close",
                60,
                t("settings.shortcuts.help.closePane"),
                "x",
                kw(&["pane", "close"]),
                command("workspace.pane.close", Value::Null),
                true,
                "workspace-pane-close",
            ));
            out.push(item(
                "pane:focus-mode-toggle",
                62,
                t("settings.shortcuts.help.toggleFocusMode"),
                "arrow-down-to-line",
                kw(&["pane", "focus", "mode", "toggle"]),
                command("view.toggle.focus", Value::Null),
                true,
                "toggle-focus",
            ));
        }
        let copy_path = if path.is_empty() {
            Run::Error(t("shell.commandCenter.directoryPathUnavailable"))
        } else {
            Run::Effect(UiEffect::CopyText {
                text: path.clone(),
                toast: Some(t("sidebar.workspace.toasts.pathCopied")),
            })
        };
        out.push(item(
            "copy-path",
            22,
            t("shell.commandCenter.copyDirectoryPath"),
            "copy",
            kw(&[
                "copy",
                "path",
                "directory",
                "folder",
                "cwd",
                "workspace",
                "복사",
                "경로",
                "디렉터리",
                "워크스페이스",
            ]),
            copy_path,
            true,
            "",
        ));
        if !branch.is_empty() {
            let mut words = kw(&["copy", "branch", "git"]);
            words.push(branch.clone());
            let effect = UiEffect::CopyText {
                text: branch.clone(),
                toast: Some(t("sidebar.workspace.toasts.branchNameCopied")),
            };
            out.push(item(
                "copy-branch-name",
                23,
                t("workspace.header.actions.copyBranchName"),
                "git-branch",
                words,
                Run::Effect(effect),
                true,
                "",
            ));
        }
        out.push(item(
            "toggle-explorer-sidebar",
            25,
            t("workspace.tabs.explorerSidebar.toggle"),
            "panel-right",
            kw(&[
                "toggle", "sidebar", "explorer", "files", "git", "log", "commit",
            ]),
            command("sidebar.toggle.right", Value::Null),
            true,
            "toggle-right-sidebar",
        ));
        if !can_split {
            out.push(item(
                "toggle-focus-mode",
                26,
                t("settings.shortcuts.help.toggleFocusMode"),
                "focus",
                kw(&["toggle", "focus", "zen", "distraction", "fullscreen"]),
                command("view.toggle.focus", Value::Null),
                true,
                "toggle-focus",
            ));
        }
        out
    }

    fn session_section(&self, ctx: &UiContext) -> Section {
        let hosts = host::hosts(&ctx.state);
        let results = results::rank_built_in(
            sessions(&ctx.state, &hosts),
            &self.query,
            self.filter == Filter::Sessions,
        );
        Section {
            id: "sessions".into(),
            band: i64::from(self.query.trim().is_empty()),
            rank: 3,
            title: Some(t("shell.commandCenter.sessions")),
            score: results.first().and_then(|row| row.score),
            results,
        }
    }

    /// Preserve daemon ordering within the section, even when the daemon matches
    /// a file the local scorer would omit.
    fn file_section(&self, ctx: &UiContext) -> Section {
        let target = ctx.layout.selected_target();
        let mut matcher = Matcher::new(&self.query, false);
        let rows: Vec<_> = match target {
            Some(target) => self
                .file_entries
                .iter()
                .map(|(path, name, directory)| {
                    // These are literal directory entries, not links. Preserve
                    // the owner's cwd and filenames containing a "#L" suffix.
                    let effect = UiEffect::OpenTab {
                        target: PanelTarget::new(
                            "file",
                            &target.server_id,
                            &target.workspace_id,
                            &target.cwd,
                        )
                        .with_id(path)
                        .with_data(json!({"path": path})),
                        placement: TabPlacement::Main,
                    };
                    let mut row = ResultRow::new(
                        format!("file:{path}"),
                        Kind::File,
                        name.clone(),
                        Run::Effect(effect),
                    );
                    row.subtitle = directory.clone();
                    row.score = results::Score::for_fields(&mut matcher, &[name, path], []);
                    row.icon = Icon::File(name.clone());
                    row
                })
                .collect(),
            None => Vec::new(),
        };
        let score = rows.first().and_then(|row| row.score);
        Section {
            id: "files".into(),
            band: i64::from(score.is_none()),
            rank: 4,
            title: Some(t("shell.commandCenter.files")),
            results: rows,
            score,
        }
    }

    fn sections(&self, ctx: &UiContext) -> Vec<Section> {
        match self.filter {
            Filter::Picker => return vec![filter_picker(ctx.layout.selected_target())],
            Filter::Files => return vec![self.file_section(ctx)],
            Filter::Sessions => return vec![self.session_section(ctx)],
            Filter::Models => return self.models.section(ctx, &self.query).into_iter().collect(),
            _ => {}
        }
        let mut sections = results::contribution_sections(&self.contributions(ctx), &self.query);
        if self.filter == Filter::All {
            sections.push(self.session_section(ctx));
            if !self.query.trim().is_empty() {
                sections.push(self.file_section(ctx));
                sections.extend(self.models.section(ctx, &self.query));
            }
        }
        sections
    }

    fn rebuild(&mut self, cx: &mut Cx, ctx: &UiContext) {
        let previous_active = self.active_id.clone();
        let projection = results::project_rows(self.sections(ctx));
        self.height_key = None;
        self.session_directories = if projection.has_sessions() {
            SessionDirectories::capture(&ctx.state)
        } else {
            SessionDirectories::default()
        };
        let old_position = self
            .projection
            .as_ref()
            .filter(|_| self.moved)
            .and_then(|old| active_position(old, self.active_id.as_deref()));
        reconcile_active(
            &projection,
            old_position,
            &mut self.active_id,
            &mut self.moved,
            &mut self.reveal_pending,
        );
        let query_changed = self.row_query != self.query;
        let list = self.view.portal_list(id!(list));
        for (index, row) in projection.rows.iter().enumerate() {
            let same = self
                .projection
                .as_ref()
                .and_then(|old| old.rows.get(index))
                .is_some_and(|old| same_row(old, row));
            let selection_changed = previous_active != self.active_id
                && row_id(row).is_some_and(|id| {
                    previous_active.as_deref() == Some(id) || self.active_id.as_deref() == Some(id)
                });
            if (!same || query_changed || selection_changed)
                && let Some((_, item)) = list.get_item(index)
            {
                item.redraw(cx);
            }
        }
        if query_changed {
            self.row_query.clone_from(&self.query);
        }
        self.projection = Some(projection);
    }

    fn move_active(&mut self, delta: isize) {
        let Some(projection) = &self.projection else {
            return;
        };
        let rows = &projection.selectable;
        if rows.is_empty() {
            return;
        }
        let current = rows.iter().position(|i| {
            matches!(&projection.rows[*i], ListRow::Result(result) if Some(&result.id) == self.active_id.as_ref())
        });
        let start = current.unwrap_or(if delta < 0 { 0 } else { rows.len() - 1 });
        let next = (start as isize + delta).rem_euclid(rows.len() as isize) as usize;
        self.active_id = row_id(&projection.rows[rows[next]]).map(str::to_owned);
        self.moved = true;
        self.reveal_pending = true;
    }

    fn select(&mut self, cx: &mut Cx, scope: &mut Scope, row: ResultRow) {
        let effect = match row.run {
            Run::Filter(filter) => {
                if self.filter != Filter::Picker {
                    self.query.clear();
                    self.view.wa_input(id!(query)).set_text(cx, "");
                }
                self.set_filter(cx, scope, filter);
                return;
            }
            Run::Command(action, args) => UiEffect::RunCommand { action, args },
            Run::Effect(effect) => effect,
            Run::Error(message) => UiEffect::Toast {
                message,
                is_error: true,
            },
        };
        // Widget actions are broadcast to every window. Deliver the actual
        // command through this window's context, never another open palette.
        self.dismiss(cx, scope);
        if let Some(ctx) = scope.data.get_mut::<UiContext>() {
            // Settings deliberately survives ordinary background tab changes.
            // An explicit selection here should instead show its destination.
            if matches!(&effect, UiEffect::OpenTab { .. })
                || matches!(&effect, UiEffect::RunCommand { action, .. }
                    if action == "agent.new" || action.starts_with("workspace.")
                    || action.starts_with("session.navigate.") || action.starts_with("sidebar."))
            {
                ctx.push(UiEffect::Navigate(crate::common::Route::Welcome));
            }
            ctx.push(effect);
        }
    }

    fn dismiss(&mut self, cx: &mut Cx, scope: &mut Scope) {
        self.close_panel(cx);
        if let Some(ctx) = scope.data.get_mut::<UiContext>() {
            ctx.effects.append(&mut self.pending_effects);
        }
        // The shell mirrors the modal's open flag on its next action batch.
        cx.widget_action(self.widget_uid(), &scope.path, ModalAction::Dismissed);
    }

    fn close_panel(&mut self, cx: &mut Cx) {
        if self.open {
            self.open = false;
            self.focus_query = false;
            self.cancel_recency(cx);
            self.session_directories = SessionDirectories::default();
            self.projection = None;
            self.pending_search = None;
            self.file_request = None;
            self.file_loading = false;
            self.file_error = None;
            self.file_entries.clear();
            self.pending.forget(|_| true);
            self.models = Catalog::default();
            self.shortcuts.reset(cx);
            let query = self.view.wa_input(id!(query));
            query.input().release_focus(cx);
            self.pending_effects.push(UiEffect::SetFocusScope {
                owner: query.widget_uid(),
                scope: None,
            });
            self.view.wa_modal(id!(modal)).close(cx);
            cx.stop_timer(self.file_timer);
            self.file_timer = Timer::default();
        }
    }

    fn toggle_picker(&mut self, cx: &mut Cx, scope: &mut Scope) {
        let filter = if self.filter == Filter::Picker {
            Filter::All
        } else {
            Filter::Picker
        };
        self.set_filter(cx, scope, filter);
    }

    fn set_filter(&mut self, cx: &mut Cx, scope: &mut Scope, filter: Filter) {
        self.filter = filter;
        self.active_id = None;
        self.moved = false;
        self.reveal_pending = true;
        self.scroll_reset = true;
        self.focus_query = true;
        if let Some(ctx) = scope.data.get_mut::<UiContext>() {
            self.present(cx, ctx);
        }
        self.view.widget(id!(list)).redraw(cx);
    }

    fn cancel_recency(&mut self, cx: &mut Cx) {
        if !self.recency_timer.is_empty() {
            cx.stop_timer(self.recency_timer);
            self.recency_timer = Timer::empty();
        }
    }

    fn present(&mut self, cx: &mut Cx, ctx: &UiContext) {
        self.cancel_recency(cx);
        let view = self.root();
        self.compact = ctx.compact;
        self.presentation_key = Some((ctx.layout.selected.clone(), crate::theme::epoch()));
        self.shortcuts.update_palette(ctx.preferences());
        self.sync_file_search(cx, ctx);
        let search_models = self.filter == Filter::Models
            || (self.filter == Filter::All && !self.query.trim().is_empty());
        if search_models {
            self.models.sync(ctx);
        }
        self.rebuild(cx, ctx);
        let scoped = !matches!(self.filter, Filter::All | Filter::Picker);
        view.widget(id!(filters)).set_visible(cx, !scoped);
        let filters = view.wa_button(id!(filters));
        let picking = self.filter == Filter::Picker;
        filters.set_icon(cx, if picking { "x" } else { "list-filter" });
        filters.set_tooltip(
            cx,
            &t(if picking {
                "palette.all"
            } else {
                "palette.filter"
            }),
        );
        view.widget(id!(scope_chip)).set_visible(cx, scoped);
        let chip = view.wa_button(id!(scope_chip));
        chip.set_icon(cx, self.filter.icon());
        // Leave a useful editor even at large system text sizes. The list still
        // names the active scope in its section header.
        let icon_only = ctx.compact && crate::theme::current_typography().ui_size(14.0) > 18.0;
        chip.set_text(
            cx,
            &if icon_only {
                String::new()
            } else {
                t(self.filter.label())
            },
        );
        chip.set_tooltip(cx, &t("palette.all"));
        view.wa_input(id!(query)).set_empty_text(
            cx,
            t(match self.filter {
                Filter::Files => "shell.commandCenter.filePlaceholder",
                Filter::Models => "modelSelector.searchPlaceholder",
                Filter::Picker => "palette.filter",
                Filter::All => "palette.placeholder",
                _ => "common.placeholders.search",
            }),
        );
        let loading = self.file_loading || (search_models && self.models.loading());
        view.widget(id!(file_spinner)).set_visible(cx, loading);
        let error = self
            .file_error
            .as_ref()
            .map(|e| format!("{}: {e}", t("common.errors.error")))
            .unwrap_or_default();
        set_optional(cx, &view.widget(id!(file_error)), &error);
        let empty = self.projection.as_ref().is_some_and(|p| p.rows.is_empty())
            && !loading
            && self.file_error.is_none();
        set_optional(
            cx,
            &view.widget(id!(no_matches)),
            if !empty {
                String::new()
            } else if self.filter == Filter::Files && self.file_request.is_none() {
                t("palette.needDirectory")
            } else if self.filter == Filter::Models && self.models.unavailable() {
                t("palette.modelUnavailable")
            } else {
                t("shell.commandCenter.noMatches")
            }
            .as_str(),
        );
        // Key-hint footer: desktop layouts only (phones and compact windows have no keys to hint).
        let footer = if host::is_mobile() || self.compact {
            String::new()
        } else {
            let mut text = t("palette.keys");
            let files = Self::shortcut(ctx, "search-files");
            if self.filter != Filter::Files && !files.is_empty() {
                text = format!(
                    "{text} · {}",
                    ta("shell.commandCenter.filesHint", &[("shortcut", &files)])
                );
            }
            text
        };
        set_optional(cx, &view.widget(id!(footer)), &footer);
    }

    /// Sizes the list to its rows within the room the chrome leaves under the panel's cap,
    /// then positions it: at its top once the rows were replaced, and with the selected row
    /// (and the header of a section it opens) whole once per user command.
    fn layout_list(&mut self, cx: &mut Cx, compact: bool) {
        let Some(projection) = &self.projection else {
            return;
        };
        let key = (compact, crate::theme::epoch());
        if self.height_key != Some(key) {
            self.row_heights.clear();
            self.row_heights.extend(
                projection
                    .rows
                    .iter()
                    .map(|row| results::row_height(row, compact)),
            );
            self.height_key = Some(key);
        }
        let heights = &self.row_heights;
        let room = (self.max_height - self.chrome.unwrap_or(ESTIMATED_CHROME)).max(0.0);
        let height = if projection
            .selectable
            .first()
            .is_some_and(|first| heights[..=*first].iter().sum::<f64>() > room)
        {
            // Never round a short landscape viewport down to just a heading.
            room
        } else {
            results::list_height(heights, room)
        };
        if (height - self.list_height).abs() > 0.5 {
            self.list_height = height;
            self.view
                .widget(id!(list))
                .apply_over(cx, live! { height: (height) });
        }
        let list = self.view.portal_list(id!(list));
        if std::mem::take(&mut self.scroll_reset) {
            list.set_first_id_and_scroll(0, 0.0);
        }
        if !self.reveal_pending {
            return;
        }
        if let Some(active) = &self.active_id
            && let Some(index) = projection
                .rows
                .iter()
                .position(|r| row_id(r) == Some(active.as_str()))
        {
            let (mut top, bottom) = results::reveal_span(&projection.rows, index);
            if heights[top..=bottom].iter().sum::<f64>() > height {
                top = bottom;
            }
            let current = (list.first_id(), list.scroll_position());
            if let Some((first, scroll)) =
                results::reveal_anchor(heights, current, height, top, bottom)
            {
                list.set_first_id_and_scroll(first, scroll);
                list.redraw(cx);
            }
        }
        self.reveal_pending = false;
    }

    /// Records the drawn chrome around the list; a change lays the list out again next frame
    /// (a redraw requested while drawing is dropped).
    fn measure_chrome(&mut self, cx: &mut Cx) {
        let chrome = self.view.widget(id!(chrome_top)).area().rect(cx).size.y
            + self.view.widget(id!(chrome_bottom)).area().rect(cx).size.y;
        if self.chrome.is_none_or(|old| (old - chrome).abs() > 0.5) {
            self.chrome = Some(chrome);
            self.reveal_pending = true;
            self.relayout = cx.new_next_frame();
        }
    }

    fn draw_rows(
        &mut self,
        cx: &mut Cx2d,
        scope: &mut Scope,
        list: &mut PortalList,
        ctx_compact: bool,
    ) {
        let Some(projection) = &self.projection else {
            return;
        };
        list.set_item_range(cx, 0, projection.rows.len());
        let inset = results::row_inset(ctx_compact);
        let query = if self.filter == Filter::Picker {
            ""
        } else {
            &self.query
        };
        let mut matcher = Matcher::new(query, false);
        while let Some(index) = list.next_visible_item(cx) {
            let Some(row) = projection.rows.get(index) else {
                continue;
            };
            match row {
                ListRow::Section { title, divider } => {
                    let item = list.item(cx, index, live_id!(SectionRow));
                    let height = self.row_heights[index];
                    let layout = (height, -1.0);
                    if self.row_layouts.get(&item.widget_uid()) != Some(&layout) {
                        self.row_layouts.insert(item.widget_uid(), layout);
                        let label_height = crate::shell::chrome::text_line_height(
                            results::SECTION_TITLE_HEIGHT,
                            12.0,
                        );
                        item.apply_over(cx, live! {
                            height: (height), optimize: DrawList, title = { height: (label_height) }
                        });
                    }
                    item.widget(id!(divider)).set_visible(cx, *divider);
                    set_optional(cx, &item.widget(id!(title)), title.as_deref().unwrap_or(""));
                    item.draw_all(cx, scope);
                }
                ListRow::Result(result) => {
                    let template = match result.kind {
                        Kind::File => live_id!(FileRow),
                        _ if result.two_line() => live_id!(TwoLineRow),
                        _ => live_id!(ActionRow),
                    };
                    let item = list.item(cx, index, template);
                    let active = self.active_id.as_deref() == Some(result.id.as_str());
                    item.as_surface().set_role(
                        cx,
                        if active {
                            SurfaceRole::Surface1
                        } else {
                            SurfaceRole::Transparent
                        },
                    );
                    let height = self.row_heights[index];
                    let layout = (height, inset);
                    if self.row_layouts.get(&item.widget_uid()) != Some(&layout) {
                        self.row_layouts.insert(item.widget_uid(), layout);
                        item.apply_over(
                            cx,
                            live! { height: (height), padding: { top: (inset), bottom: (inset) }, optimize: DrawList },
                        );
                    }
                    let title = item.wa_match_text(id!(title));
                    let two_lines = result.two_line();
                    title.set_line_height(
                        cx,
                        crate::shell::chrome::text_line_height(
                            if two_lines { 18.0 } else { 20.0 },
                            14.0,
                        ),
                    );
                    if two_lines {
                        item.wa_match_text(id!(subtitle)).set_line_height(
                            cx,
                            crate::shell::chrome::text_line_height(16.0, 12.0),
                        );
                    }
                    let title_span = MatchSpan::new(&result.title, &mut matcher, false);
                    match result.kind {
                        Kind::File => {
                            let mut spans = vec![title_span];
                            if !result.subtitle.is_empty() {
                                spans.push(MatchSpan {
                                    text: " ".into(),
                                    marks: Vec::new(),
                                    muted: true,
                                });
                                spans.push(MatchSpan::new(&result.subtitle, &mut matcher, true));
                            }
                            title.set(cx, spans, None);
                        }
                        Kind::Agent | Kind::Action if two_lines => {
                            title.set(cx, vec![title_span], None);
                            // Never match or truncate the relative timestamp.
                            item.wa_match_text(id!(subtitle)).set(
                                cx,
                                vec![MatchSpan::new(&result.subtitle, &mut matcher, true)],
                                result.activity_at,
                            );
                        }
                        Kind::Action | Kind::Agent => {
                            title.set(cx, vec![title_span], None);
                            item.wa_match_text(id!(subtitle)).set_visible(cx, false);
                            let shortcut = item.widget(id!(shortcut));
                            shortcut.set_visible(cx, !result.shortcut.is_empty());
                            shortcut
                                .wa_shortcut_badge(id!(badge))
                                .set_label(cx, &result.shortcut);
                        }
                    }
                    let glyph = item.wa_icon(id!(glyph));
                    let file = item.wa_file_icon(id!(file));
                    let provider = item.widget(id!(provider_box));
                    let mark = item.widget(id!(mark_box));
                    glyph.set_visible(cx, matches!(&result.icon, Icon::Glyph(_)));
                    file.set_visible(cx, matches!(&result.icon, Icon::File(_)));
                    provider.set_visible(cx, matches!(&result.icon, Icon::Provider { .. }));
                    mark.set_visible(
                        cx,
                        matches!(
                            &result.icon,
                            Icon::Provider {
                                bucket: Some(_),
                                ..
                            }
                        ),
                    );
                    match &result.icon {
                        Icon::None => {}
                        Icon::Glyph(name) => {
                            glyph.set_icon(cx, name);
                        }
                        Icon::File(name) => {
                            file.set_name(cx, name);
                        }
                        Icon::Provider {
                            provider: name,
                            bucket,
                        } => {
                            item.provider_icon(id!(provider))
                                .set_provider(cx, name, None);
                            item.status_mark(id!(mark)).set_status(cx, *bucket);
                        }
                    }
                    item.draw_all(cx, scope);
                }
            }
        }
    }
}

fn filter_picker(target: Option<&PanelTarget>) -> Section {
    let mut results = Vec::new();
    for filter in [
        Filter::Sessions,
        Filter::Models,
        Filter::Files,
        Filter::Commands,
        Filter::Settings,
        Filter::Tools,
        Filter::All,
    ] {
        let available = match filter {
            Filter::Models => target.is_some_and(models::eligible),
            Filter::Files => target.is_some_and(|t| !t.server_id.is_empty() && !t.cwd.is_empty()),
            Filter::Tools => target.is_some_and(|t| t.kind == "agent" && t.id.is_some()),
            _ => true,
        };
        if available {
            let mut row = ResultRow::new(
                format!("filter:{filter:?}"),
                Kind::Action,
                t(filter.label()),
                Run::Filter(filter),
            );
            row.icon = Icon::Glyph(filter.icon());
            results.push(row);
        }
    }
    Section {
        id: "filters".into(),
        band: 0,
        rank: 0,
        title: Some(t("palette.filter")),
        results,
        score: None,
    }
}

fn row_id(row: &ListRow) -> Option<&str> {
    match row {
        ListRow::Result(result) => Some(result.id.as_str()),
        ListRow::Section { .. } => None,
    }
}

/// "Next session needing input": across hosts, the top-level session that needs attention
/// most (permission, error, finished; oldest first), skipping the session already shown.
fn next_attention(
    state: &psess_gui_core::CoreState,
    hosts: &[host::Host<'_>],
    selected: Option<&PanelTarget>,
) -> Option<UiEffect> {
    let current = selected.filter(|t| t.kind == "agent");
    let chosen = results::pick_attention_agent(sessions(state, hosts).filter(|session| {
        !current.is_some_and(|target| {
            target.server_id == session.server
                && target.id.as_deref() == Some(str_of(session.agent, "id"))
        })
    }))?;
    let target = crate::shell::commands::navigation_agent_target(chosen.server, chosen.agent, None);
    Some(UiEffect::OpenTab {
        target,
        placement: TabPlacement::Main,
    })
}

/// Settings pages as query-only rows: (route page, label key, icon, English + Korean keywords).
const SETTINGS_PAGES: &[(&str, &str, &str, &[&str])] = &[
    (
        "general",
        "settings.sections.general",
        "settings",
        &[
            "general",
            "language",
            "send",
            "terminal",
            "scrollback",
            "일반",
            "언어",
            "전송",
            "터미널",
            "스크롤백",
        ],
    ),
    (
        "appearance",
        "settings.sections.appearance",
        "palette",
        &[
            "appearance",
            "theme",
            "dark",
            "light",
            "font",
            "모양",
            "테마",
            "다크",
            "라이트",
            "글꼴",
        ],
    ),
    (
        "sidebar",
        "settings.sections.sidebar",
        "panel-left",
        &["sidebar", "navigation", "사이드바", "탐색"],
    ),
    (
        "chat",
        "settings.sections.chat",
        "message-square",
        &[
            "chat",
            "reasoning",
            "outline",
            "tool",
            "채팅",
            "추론",
            "개요",
            "도구",
        ],
    ),
    (
        "files",
        "settings.sections.files",
        "files",
        &["files", "file", "panels", "markdown", "파일", "패널"],
    ),
    (
        "shortcuts",
        "settings.sections.shortcuts",
        "keyboard",
        &[
            "shortcuts",
            "keys",
            "keybindings",
            "hotkeys",
            "단축키",
            "키보드",
        ],
    ),
    (
        "notifications",
        "settings.sections.notifications",
        "bell",
        &[
            "notifications",
            "sound",
            "alerts",
            "permission",
            "알림",
            "소리",
            "권한",
        ],
    ),
    (
        "diagnostics",
        "settings.sections.diagnostics",
        "stethoscope",
        &["diagnostics", "debug", "logs", "진단", "디버그", "로그"],
    ),
    (
        "about",
        "settings.sections.about",
        "info",
        &["about", "version", "update", "정보", "버전", "업데이트"],
    ),
    (
        "host/host",
        "settings.hostSections.host",
        "layout-dashboard",
        &[
            "host",
            "overview",
            "name",
            "color",
            "remove",
            "호스트",
            "개요",
            "이름",
            "색상",
            "제거",
        ],
    ),
    (
        "host/projects",
        "settings.hostSections.projects",
        "folder-git-2",
        &["projects", "directories", "folders", "프로젝트", "폴더"],
    ),
    (
        "host/server",
        "settings.hostSections.server",
        "server",
        &[
            "server",
            "daemon",
            "password",
            "listen",
            "direct",
            "pair",
            "qr",
            "relay",
            "web",
            "restart",
            "logs",
            "서버",
            "데몬",
            "비밀번호",
            "접속",
            "페어링",
            "릴레이",
            "재시작",
            "로그",
        ],
    ),
    (
        "host/connections",
        "settings.hostSections.connections",
        "cable",
        &["connections", "app", "ssh", "relay", "direct", "연결", "앱"],
    ),
    (
        "host/peers",
        "settings.hostSections.peers",
        "waypoints",
        &[
            "daemon",
            "peers",
            "connected",
            "link",
            "hub",
            "delegate",
            "remote",
            "데몬",
            "연결",
            "허브",
            "원격",
            "위임",
        ],
    ),
    (
        "host/agents",
        "settings.hostSections.agents",
        "bot",
        &[
            "agents",
            "skills",
            "prompt",
            "profiles",
            "mcp",
            "에이전트",
            "스킬",
            "프롬프트",
            "프로필",
        ],
    ),
    (
        "host/metadata",
        "settings.hostSections.metadata",
        "sparkles",
        &[
            "metadata",
            "titles",
            "generation",
            "메타데이터",
            "제목",
            "생성",
        ],
    ),
    (
        "host/providers",
        "settings.hostSections.providers",
        "boxes",
        &[
            "providers",
            "models",
            "claude",
            "codex",
            "프로바이더",
            "모델",
        ],
    ),
    (
        "host/usage",
        "settings.hostSections.usage",
        "gauge",
        &[
            "usage",
            "limits",
            "tokens",
            "cost",
            "사용량",
            "한도",
            "토큰",
            "비용",
        ],
    ),
    (
        "host/terminals",
        "settings.hostSections.terminals",
        "square-terminal",
        &["terminals", "profiles", "hooks", "터미널", "프로필", "훅"],
    ),
    (
        "host/plugins",
        "settings.hostSections.plugins",
        "plug",
        &["plugins", "extensions", "플러그인", "확장"],
    ),
];

/// One query-only row per settings page; host pages need a host and open on `host_id`.
fn settings_pages(host_id: Option<&str>) -> Vec<Contribution> {
    const DESKTOP_ONLY: [&str; 1] = ["shortcuts"];
    let section = t("sidebar.actions.settings");
    let mut out = Vec::new();
    for (index, &(page, label, icon, keywords)) in SETTINGS_PAGES.iter().enumerate() {
        let host_page = page.starts_with("host/");
        if (host::is_mobile() && DESKTOP_ONLY.contains(&page)) || (host_page && host_id.is_none()) {
            continue;
        }
        let title = ta(
            if host_page {
                "shell.commandCenter.hostSettingsPage"
            } else {
                "shell.commandCenter.settingsPage"
            },
            &[("name", &t(label))],
        );
        let mut words: Vec<String> = keywords.iter().map(|k| k.to_string()).collect();
        words.extend(["settings", "설정"].map(String::from));
        let route = crate::common::Route::Settings {
            host_id: if host_page {
                host_id.map(str::to_owned)
            } else {
                None
            },
            page: page.to_owned(),
        };
        out.push(Contribution {
            id: format!("settings:{page}"),
            group: "settings".into(),
            group_rank: 1,
            rank: index as i64,
            keywords: words,
            query_only: true,
            title,
            section_title: section.clone(),
            icon,
            shortcut: String::new(),
            run: Run::Effect(UiEffect::Navigate(route)),
        });
    }
    out
}

impl Widget for CommandCenterPanel {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if let Some(ctx) = scope.data.get_mut::<UiContext>() {
            self.handle_core(cx, ctx);
            if self.recency_timer.is_event(event).is_some() {
                self.recency_timer = Timer::empty();
                self.refresh_recency(cx, ctx);
            }
            if self.file_timer.is_event(event).is_some() {
                self.file_timer = Timer::default();
                self.run_file_search(ctx);
            }
            if self.relayout.is_event(event).is_some() {
                self.view.widget(id!(list)).redraw(cx);
            }
            let revision = crate::features::files::revision();
            if self.open && revision != self.files_revision {
                self.files_revision = revision;
                self.refresh_file_icons(cx);
            }
        }
        if !self.open {
            if matches!(
                event,
                Event::KeyFocus(_) | Event::KeyFocusLost(_) | Event::Actions(_)
            ) {
                self.view.handle_event(cx, event, scope);
            }
            return;
        }
        self.shortcuts.handle_timer(event);
        if let Event::KeyDown(key) = event {
            // Shell shortcuts are suppressed while a modal owns keyboard input.
            if let Some(dispatch) = self.shortcuts.handle_key(cx, key, "editable", false) {
                if let Some(dispatch) = dispatch {
                    match dispatch.action.as_str() {
                        "command-center.toggle" => self.dismiss(cx, scope),
                        "command-center.files" => self.set_filter(cx, scope, Filter::Files),
                        _ => unreachable!(),
                    }
                }
                return;
            }
            if key.key_code == KeyCode::Tab
                && !key.modifiers.control
                && !key.modifiers.logo
                && !key.modifiers.alt
            {
                if !key.is_repeat {
                    self.toggle_picker(cx, scope);
                }
                return;
            }
            if key.key_code == KeyCode::Backspace
                && self.filter != Filter::All
                && self.query.is_empty()
                && self.view.wa_input(id!(query)).key_focus(cx)
            {
                self.set_filter(cx, scope, Filter::All);
                return;
            }
        }
        self.view.handle_event(cx, event, scope);
        let Event::Actions(actions) = event else {
            return;
        };
        let view = self.root();
        if !view.wa_modal(id!(modal)).is_open() {
            self.dismiss(cx, scope);
            return;
        }
        let input = view.wa_input(id!(query));
        if let Some(text) = input.changed(actions)
            && text != self.query
        {
            self.query = text;
            if self.filter == Filter::Picker {
                self.filter = Filter::All;
            }
            self.active_id = None;
            self.moved = false;
            self.reveal_pending = true;
            self.scroll_reset = true;
            if let Some(ctx) = scope.data.get_mut::<UiContext>() {
                self.present(cx, ctx);
            }
            self.view.widget(id!(list)).redraw(cx);
        }
        if let Some(key) = input.key_down_unhandled(actions)
            && matches!(key.key_code, KeyCode::ArrowDown | KeyCode::ArrowUp)
        {
            let previous = self.active_id.clone();
            self.move_active(if key.key_code == KeyCode::ArrowDown {
                1
            } else {
                -1
            });
            if previous != self.active_id {
                let list = self.view.portal_list(id!(list));
                if let Some(projection) = &self.projection {
                    for (index, row) in projection.rows.iter().enumerate() {
                        let Some(id) = row_id(row) else { continue };
                        if (previous.as_deref() == Some(id)
                            || self.active_id.as_deref() == Some(id))
                            && let Some((_, item)) = list.get_item(index)
                        {
                            item.as_surface().set_role(
                                cx,
                                if self.active_id.as_deref() == Some(id) {
                                    SurfaceRole::Surface1
                                } else {
                                    SurfaceRole::Transparent
                                },
                            );
                        }
                    }
                }
                self.layout_list(cx, self.compact);
            }
        }
        if input.escaped(actions) {
            self.dismiss(cx, scope);
            return;
        }
        if view.wa_button(id!(filters)).clicked(actions) {
            self.toggle_picker(cx, scope);
            return;
        }
        if view.wa_button(id!(scope_chip)).clicked(actions) {
            self.set_filter(cx, scope, Filter::All);
            return;
        }
        let chosen = if input.returned(actions).is_some() {
            self.active_id.clone()
        } else {
            let list = view.portal_list(id!(list));
            list.items_with_actions(actions)
                .into_iter()
                .find_map(|(index, item)| {
                    item.as_surface()
                        .clicked(actions)
                        .then(|| {
                            self.projection
                                .as_ref()
                                .and_then(|p| p.rows.get(index))
                                .and_then(row_id)
                                .map(str::to_owned)
                        })
                        .flatten()
                })
        };
        if let Some(id) = chosen {
            let row = self.projection.as_ref().and_then(|p| {
                p.rows.iter().find_map(|r| match r {
                    ListRow::Result(result) if result.id == id => Some((**result).clone()),
                    _ => None,
                })
            });
            if let Some(row) = row {
                self.select(cx, scope, row);
            }
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        if !self.open {
            return self.view.draw_walk(cx, scope, walk);
        }
        let compact = scope.data.get_mut::<UiContext>().map(|ctx| {
            let compact = ctx.compact;
            if self.compact != compact
                || self
                    .presentation_key
                    .as_ref()
                    .is_none_or(|(selected, epoch)| {
                        *selected != ctx.layout.selected || *epoch != crate::theme::epoch()
                    })
            {
                self.present(cx, ctx);
            }
            compact
        });
        let size = cx.current_pass_size();
        let sheet = host::is_mobile() && compact.unwrap_or(false);
        // The panel lies in the safe area above the keyboard; the backdrop still fills the pass.
        let insets = crate::shell::platform::safe_insets();
        let inset = [
            insets.top,
            insets.right,
            insets.bottom_occlusion(),
            insets.left,
        ];
        if self.panel_bounds != Some((sheet, size, inset)) {
            self.panel_bounds = Some((sheet, size, inset));
            let [top_inset, right_inset, bottom_inset, left_inset] = inset;
            let available = dvec2(
                (size.x - left_inset - right_inset).max(0.0),
                (size.y - top_inset - bottom_inset).max(0.0),
            );
            let (align_y, top, width, height) = if sheet {
                (1.0, top_inset, available.x, (size.y * 0.6).min(available.y))
            } else {
                (
                    0.0,
                    top_inset + 48.0,
                    640.0_f64.min(available.x * 0.92),
                    560.0_f64
                        .min(available.y * 0.8)
                        .min((available.y - 48.0).max(0.0)),
                )
            };
            self.max_height = height;
            self.reveal_pending = true;
            self.view
                .widget(id!(modal))
                .apply_over(cx, live! { align: { y: (align_y) } });
            self.view.widget(id!(frame)).apply_over(cx, live! {
                padding: { top: (top), right: (right_inset), bottom: (bottom_inset), left: (left_inset) }
            });
            let panel = self.view.widget(id!(panel));
            panel.apply_over(cx, live! { width: (width) });
            // The dialog fits its rows up to the cap. The sheet keeps the cap so its query
            // field, at the sheet's top above the keyboard, holds still while results change.
            if sheet {
                panel.apply_over(cx, live! { height: (height) });
            } else {
                panel.apply_over(cx, live! { height: Fit });
            }
        }
        self.layout_list(cx, compact.unwrap_or(false));
        while let Some(item) = self.view.draw_walk(cx, scope, walk).step() {
            let list_ref = item.as_portal_list();
            if let Some(mut list) = list_ref.borrow_mut() {
                self.draw_rows(cx, scope, &mut list, compact.unwrap_or(false));
            }
        }
        self.measure_chrome(cx);
        if self.focus_query {
            self.focus_query = false;
            self.view.wa_input(id!(query)).set_key_focus(cx);
        }
        DrawStep::done()
    }
}

impl CommandCenterPanelRef {
    /// Opens the palette, optionally in the Files scope.
    pub fn open(&self, cx: &mut Cx, files: bool) {
        let Some(mut inner) = self.borrow_mut() else {
            return;
        };
        inner.cancel_recency(cx);
        inner.open = true;
        inner.presentation_key = None;
        inner.filter = if files { Filter::Files } else { Filter::All };
        inner.query.clear();
        inner.active_id = None;
        inner.moved = false;
        inner.reveal_pending = true;
        inner.scroll_reset = true;
        inner.file_request = None;
        inner.focus_query = true;
        for id in [id!(chrome_top), id!(chrome_bottom)] {
            inner
                .view
                .widget(id)
                .apply_over(cx, live! { optimize: DrawList });
        }
        inner.view.wa_input(id!(query)).set_text(cx, "");
        inner.view.wa_modal(id!(modal)).open(cx);
        inner.view.redraw(cx);
    }

    pub fn close(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.close_panel(cx);
        }
    }

    pub fn is_open(&self) -> bool {
        self.borrow().is_some_and(|inner| inner.open)
    }
}

#[cfg(test)]
mod redraw_tests {
    use super::*;

    #[test]
    fn session_search_does_not_expose_internal_or_managed_children() {
        assert!(listed_agent(&json!({"id":"top","parentAgentId":null})));
        assert!(!listed_agent(&json!({"id":"hidden","internal":true})));
        assert!(!listed_agent(
            &json!({"id":"archived","archivedAt":"2026-01-01"})
        ));
        assert!(!listed_agent(
            &json!({"id":"child","labels":{"paseo.parent-agent-id":"parent"}})
        ));
    }

    #[test]
    fn recency_across_hosts_preserves_keyboard_selection_and_reveals_its_new_position() {
        use psess_gui_core::{CoreState, DirectorySnapshot};
        use std::sync::Arc;

        let mut state = CoreState::new(json!({"hosts":[
            {"serverId":"one","directoryKey":1},
            {"serverId":"two","directoryKey":2}
        ]}));
        let directory = |at: &str| {
            Arc::new(DirectorySnapshot {
                agents: [Arc::new(json!({"agent":{
                    "id":"same", "title":"Build", "updatedAt":at
                }}))]
                .into_iter()
                .collect(),
                ..DirectorySnapshot::default()
            })
        };
        state.directories = Arc::new(HashMap::from([
            (1, directory("2026-01-01T00:00:02Z")),
            (2, directory("2026-01-01T00:00:01Z")),
        ]));
        let mut directories = SessionDirectories::capture(&state);
        let hosts = host::hosts(&state);
        let rows = results::rank_built_in(sessions(&state, &hosts), "build", true);
        let mut projection = results::project_rows(vec![Section {
            id: "sessions".into(),
            band: 0,
            rank: 0,
            title: Some("Sessions".into()),
            score: rows[0].score,
            results: rows,
        }]);
        let mut active = row_id(&projection.rows[2]).map(str::to_owned);
        let selected = active.clone();
        let mut moved = true;
        let mut reveal = false;
        let old = active_position(&projection, active.as_deref());
        assert_eq!(old, Some(2));

        Arc::make_mut(&mut state.directories).insert(2, directory("2026-01-01T00:00:03Z"));
        let change = refresh_sessions(&mut directories, &state, &mut projection, false);
        assert!(!change.rebuild);
        assert_eq!(change.dirty, 1..3);
        reconcile_active(&projection, old, &mut active, &mut moved, &mut reveal);
        assert_eq!(active, selected);
        assert_eq!(active_position(&projection, active.as_deref()), Some(1));
        assert!(moved && reveal);

        let change = refresh_sessions(&mut directories, &state, &mut projection, false);
        assert!(!change.rebuild && change.dirty.is_empty());
        state.value_mut()["hosts"][1]["config"] = json!({"label":"Renamed"});
        assert!(refresh_sessions(&mut directories, &state, &mut projection, false).rebuild);
    }

    #[test]
    fn filter_picker_only_offers_actions_with_a_destination() {
        let has = |target: Option<&PanelTarget>, filter| {
            filter_picker(target)
                .results
                .iter()
                .any(|row| matches!(row.run, Run::Filter(value) if value == filter))
        };
        let draft = PanelTarget::new("draft", "host", "space", "/repo").with_id("draft");
        let session = PanelTarget::agent("host", "space", "/repo", "agent", "Session");
        assert!(has(None, Filter::Settings));
        assert!(!has(None, Filter::Files));
        assert!(!has(None, Filter::Models));
        assert!(has(Some(&draft), Filter::Models));
        assert!(!has(Some(&draft), Filter::Tools));
        assert!(has(Some(&session), Filter::Tools));
    }

    #[test]
    fn command_center_retains_rows_when_only_activation_changes() {
        let row = ResultRow::new("action", Kind::Action, "Open", Run::Error("before".into()));
        let mut changed = row.clone();
        changed.run = Run::Error("after".into());
        assert!(same_row(
            &ListRow::Result(Box::new(row)),
            &ListRow::Result(Box::new(changed))
        ));
    }

    #[test]
    fn command_center_repaints_changed_recency_and_labels() {
        let row = ResultRow::new("session", Kind::Agent, "Session", Run::Error(String::new()));
        let before = ListRow::Result(Box::new(row.clone()));
        let mut changed = row.clone();
        changed.activity_at = Some(60_000);
        assert!(!same_row(&before, &ListRow::Result(Box::new(changed))));
        let mut changed = row;
        changed.title = "Renamed".into();
        assert!(!same_row(&before, &ListRow::Result(Box::new(changed))));
    }
}
