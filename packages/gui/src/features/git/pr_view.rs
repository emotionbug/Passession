//! The pull request pane (original pull_request_panel.dart `PullRequestPanel`
//! drawing): toolbar, header, checks (or GitLab pipeline), and the activity
//! timeline. Bodies are `PsessMarkdown(compact: true)`: the timeline's native
//! Markdown painter, each body its own selection region.

use super::chrome::{palette, toolbar_band, toolbar_button, ui as ui_px};
use super::host;
use super::json::{array, flag, int, object, text};
use super::model::{format_age, format_duration, now_ms};
use super::overlay::{MenuEntry, MenuItem, Overlay, OverlayHost, OverlayKind, OverlayResult};
use super::paint::{Font, GitPaint, Hits, Retained, rect, rgb, with_alpha};
use super::pr_pane::PrPane;
use super::pull_request::{
    AVATAR_FILLS, Check, Entry, Thread, activity_counts, avatar_fill_index, build_timeline,
    check_groups, check_timing, checks_outcome, classify_check, classify_gitlab_job, map_activity,
    pr_state, pull_request_checks, pull_request_number, repo_identity, thread_collapsed_by_default,
    thread_id, thread_path, timeline_items,
};
use super::store::{GitStore, pr_status};
use super::text::{t, tr};
use super::wire::payload_error;
use crate::common::overlay::tooltip_at;
use crate::common::paint::TextSpec;
use crate::common::widgets::RowMetrics;
use crate::common::{PanelTarget, UiContext, UiEffect};
use crate::features::timeline::canvas::{Canvas, ChatKit, HitTarget};
use crate::features::timeline::chat_row::{hover_key, row_scroll_delta};
use crate::features::timeline::images::{self, ImageState};
use crate::features::timeline::markdown::{self as md, MdOpts};
use crate::features::timeline::paint::{Draw, Look, MOBILE, RowState, now_seconds};
use crate::features::timeline::scrollbar::BarDrag;
use makepad_widgets::makepad_draw::event::TAP_COUNT_DISTANCE;
use makepad_widgets::*;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// One Markdown body: its selectable runs and hit regions, and the painter's
/// per-body state (parse cache, code-block scroll, copy feedback, hover).
#[derive(Default)]
struct MdBody {
    canvas: Canvas,
    state: RowState,
    revision: Option<(i64, u64)>,
    source: u64,
}

impl MdBody {
    fn scroll(&mut self, relative: DVec2, delta: DVec2) -> bool {
        let mut changed = false;
        for (vertical, delta) in [(false, delta.x), (true, delta.y)] {
            if delta == 0.0 {
                continue;
            }
            let (offsets, extents) = if vertical {
                (&mut self.state.scroll_y, &self.state.extent_y)
            } else {
                (&mut self.state.scroll_x, &self.state.extent_x)
            };
            for key in self.canvas.scroll_regions_at(relative, vertical) {
                let maximum = extents.get(key).copied().unwrap_or(0.0);
                let old = offsets.get(key).copied().unwrap_or(0.0);
                let next = (old + delta).clamp(0.0, maximum);
                if next != old {
                    offsets.insert(key.to_owned(), next);
                    changed = true;
                    break;
                }
            }
        }
        changed
    }

    // A comment can be edited under the same id. Fetching or repainting an
    // unchanged comment must not invalidate an in-progress selection.
    fn replace_source(&mut self, revision: Option<(i64, u64)>, body: &str) -> bool {
        if self.revision == revision {
            return false;
        }
        let source = crate::common::layer::inputs(body);
        let changed = self
            .revision
            .is_some_and(|old| revision.is_none_or(|new| new.0 != old.0) || source != self.source);
        self.revision = revision;
        self.source = source;
        changed
    }
}

struct BodyPress {
    key: String,
    uid: Option<u64>,
    target: Option<HitTarget>,
    // A mouse press on a link is still a possible text drag. Keep its source
    // anchor even if the pointer leaves the link before crossing the threshold.
    link_offset: Option<usize>,
}

impl BodyPress {
    fn track(&mut self, inside: bool, hit: Option<&HitTarget>, distance: f64) -> bool {
        if !inside || self.target.as_ref() != hit || distance >= TAP_COUNT_DISTANCE {
            self.target = None;
            return self.link_offset.is_some();
        }
        true
    }
}

/// Only one Markdown body can own the panel's focus and action request.
#[derive(Default)]
struct BodySelection {
    key: String,
    drag: TextSelectionController,
    uid: Option<u64>,
    rehit: Option<(DVec2, Option<TextHandleEndpoint>)>,
    handle: Option<TextHandleEndpoint>,
    highlight: Area,
    show_actions: bool,
}

impl BodySelection {
    fn begin(
        &mut self,
        canvas: &mut Canvas,
        abs: DVec2,
        offset: usize,
        unit: TextSelectionUnit,
        shift: bool,
    ) {
        let mut range = canvas.selection_span(unit, offset);
        if shift
            && unit == TextSelectionUnit::Character
            && let Some((anchor, _)) = canvas.selection
        {
            range.0 = anchor;
        }
        canvas.selection = Some(range);
        self.drag.begin(abs, self.uid.is_some(), unit, range);
        self.show_actions = self.uid.is_some() && range.0 != range.1;
    }

    fn extend_to(
        &self,
        canvas: &mut Canvas,
        hit: usize,
        endpoint: Option<TextHandleEndpoint>,
    ) -> bool {
        let range = match endpoint {
            Some(endpoint) => canvas
                .selection
                .map(|range| TextSelectionController::handle_range(range, endpoint, hit)),
            None => self
                .drag
                .extend(hit, |unit| canvas.selection_span(unit, hit)),
        };
        if range.is_none() || canvas.selection == range {
            return false;
        }
        canvas.selection = range;
        true
    }

    fn extend(
        &self,
        canvas: &mut Canvas,
        point: DVec2,
        endpoint: Option<TextHandleEndpoint>,
    ) -> bool {
        let rel = point - canvas.origin;
        let offset = if endpoint.is_some() {
            canvas.offset_at_handle(rel)
        } else {
            canvas.offset_at(rel)
        };
        offset.is_some_and(|hit| self.extend_to(canvas, hit, endpoint))
    }

    fn release(&mut self, cx: &mut Cx, canvas: &Canvas) {
        self.show_actions = self.drag.is_touch() && canvas.selected_range().is_some();
        self.drag.finish(cx);
        self.uid = None;
        self.rehit = None;
    }

    fn capabilities(canvas: &Canvas) -> TextActionCapabilities {
        TextActionCapabilities {
            copy: canvas.selected_range().is_some(),
            select_all: canvas.source_len() != 0,
            ..Default::default()
        }
    }
}

#[derive(Default)]
struct PrPart {
    layer: Retained<PrHit>,
    regions: Vec<(Rect, String)>,
    bodies: Vec<(String, Rect)>,
    height: f64,
    children: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum PrHit {
    ViewPr,
    Refresh,
    Header,
    Retry,
    ChecksToggle,
    Group(Check),
    Launch(String),
    ActivityToggle,
    Entry {
        id: String,
        default_collapsed: bool,
    },
    Kebab {
        key: String,
        body: String,
        url: String,
        thread: bool,
    },
}

#[derive(Debug)]
enum PrPurpose {
    Activity { body: String, url: String },
    Thread { url: String },
}

pub struct PrView {
    pub target: PanelTarget,
    pub pane: PrPane,
    core: psess_gui_core::CoreHandle,
    overlay: OverlayHost<PrPurpose>,
    scroll: f64,
    content: f64,
    viewport: Rect,
    checks_scroll: f64,
    checks_area: Rect,
    checks_content: f64,
    /// The checks list's unclipped viewport height (`checks_area` is its visible part).
    checks_height: f64,
    hits: Hits<PrHit>,
    /// Entry regions for reveal-on-hover kebabs.
    regions: Vec<(Rect, String)>,
    hovered: Option<PrHit>,
    hovered_region: Option<String>,
    pressed: Option<PrHit>,
    touch_scroll: makepad_widgets::scroll_bars::TouchScroll,
    bodies: HashMap<String, MdBody>,
    /// Bodies drawn this frame (key, rect), topmost last.
    body_rects: Vec<(String, Rect)>,
    body_hovered: Option<String>,
    body_pressed: Option<BodyPress>,
    owner: Area,
    selection: Option<BodySelection>,
    handles: Option<TextSelectionHandles>,
    body_bar_drag: Option<(String, BarDrag)>,
    /// The Markdown look of the frame being drawn.
    look: Option<Look>,
    heights: HashMap<String, f64>,
    parts: HashMap<String, PrPart>,
    dirty_parts: HashSet<String>,
    child_parts: Vec<Vec<String>>,
    region_owners: HashMap<String, String>,
    visible_parts: HashSet<String>,
    checkout_revision: Option<u64>,
    presentation: Option<(bool, bool, bool)>,
    pane_presentation: Option<(u64, u64)>,
    activity_revision: u64,
    checks_revision: u64,
    toolbar_presentation: Option<(bool, bool)>,
    timeline_entries: Vec<Entry>,
    timeline_counts: (usize, usize, usize),
    timeline_entries_key: Option<(i64, u64)>,
    check_index: usize,
    /// Image acquisitions register the retained body/avatar list directly.
    /// Kept false: unrelated image-cache revisions never repaint the PR pane.
    pub images_pending: bool,
}

/// Original `_launch`: only http(s) URLs open.
fn launch(ui: &mut UiContext, url: &str) {
    if url.starts_with("https://") || url.starts_with("http://") {
        ui.push(UiEffect::OpenExternal {
            url: url.to_owned(),
        });
    }
}

fn check_color(check: Check) -> Vec4 {
    let colors = palette();
    match check {
        Check::Success => colors.success,
        Check::Failure => colors.danger,
        Check::Warning | Check::ActionRequired | Check::Pending => colors.warning,
        Check::Manual | Check::Ignored => colors.muted,
    }
}

/// Original `CheckPresentationIcon`.
fn check_icon(paint: &mut GitPaint, cx: &mut Cx2d, check: Check, size: f64, center: DVec2) {
    let icon = match check {
        Check::Success => "circle-check",
        Check::Failure | Check::Warning => "circle-x",
        Check::Pending => "circle-dot",
        Check::Ignored => "circle-slash",
        // The GitLab manual gear (original inline SVG).
        Check::ActionRequired | Check::Manual => {
            return paint.manual_check(cx, size, check_color(check), center);
        }
    };
    paint.icon(cx, icon, size, check_color(check), center);
}

impl PrView {
    /// Replays paint and interaction geometry together. Nested bodies keep their
    /// own owners, so image completion and selection do not repaint sibling rows.
    fn retain(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        key: &str,
        area: Rect,
        inputs: u64,
        draw: impl FnOnce(&mut Self, &mut Cx2d, &mut GitPaint) -> f64,
    ) -> f64 {
        let (key, mut part) = self
            .parts
            .remove_entry(key)
            .unwrap_or_else(|| (key.to_owned(), PrPart::default()));
        let inputs = crate::common::layer::inputs((
            inputs,
            area.pos.x.to_bits(),
            area.pos.y.to_bits(),
            area.size.x.to_bits(),
            area.size.y.to_bits(),
            self.viewport.pos.x.to_bits(),
            self.viewport.pos.y.to_bits(),
            self.viewport.size.x.to_bits(),
            self.viewport.size.y.to_bits(),
        ));
        if let Some(children) = self.child_parts.last_mut() {
            children.push(key.clone());
        }
        if part.layer.begin(cx, area, inputs, &mut self.hits, paint) {
            let previous_height = part.height;
            let region_start = self.regions.len();
            let body_start = self.body_rects.len();
            part.children.clear();
            self.child_parts.push(std::mem::take(&mut part.children));
            part.height = draw(self, cx, paint);
            part.children = self.child_parts.pop().unwrap_or_default();
            part.regions.clear();
            part.regions
                .extend_from_slice(&self.regions[region_start..]);
            part.bodies.clear();
            part.bodies
                .extend_from_slice(&self.body_rects[body_start..]);
            part.layer.end(cx, &self.hits);
            if key.starts_with("entry:") && previous_height != part.height {
                // Borders precede Markdown measurement. Repaint this row once
                // with its settled height, including after an image changes it.
                part.layer.invalidate(cx);
            }
        } else {
            self.regions.extend_from_slice(&part.regions);
            self.body_rects.extend_from_slice(&part.bodies);
        }
        if key.starts_with("entry:") {
            for (_, id) in &part.regions {
                self.region_owners.insert(id.clone(), key.clone());
            }
        }
        let height = part.height;
        self.parts.insert(key.clone(), part);
        Self::visit_part(&self.parts, &mut self.visible_parts, &key);
        height
    }

    fn visit_part(parts: &HashMap<String, PrPart>, visible: &mut HashSet<String>, key: &str) {
        if !visible.insert(key.to_owned()) {
            return;
        }
        if let Some(part) = parts.get(key) {
            for child in &part.children {
                Self::visit_part(parts, visible, child);
            }
        }
    }

    fn retain_cursor(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        key: &str,
        c: &mut Cursor,
        inputs: u64,
        draw: impl FnOnce(&mut Self, &mut Cx2d, &mut GitPaint, &mut Cursor),
    ) {
        let top = c.y;
        let area = rect(c.left, top, c.width, c.view.size.y);
        let height = self.retain(cx, paint, key, area, inputs, |view, cx, paint| {
            draw(view, cx, paint, c);
            c.y - top
        });
        c.y = top + height;
    }

    fn dirty(&mut self, key: &str) {
        self.dirty_parts.insert(key.to_owned());
    }

    fn dirty_hit(&mut self, hit: Option<&PrHit>) {
        let Some(hit) = hit else { return };
        let key = match hit {
            PrHit::ViewPr | PrHit::Refresh => Some("toolbar".to_owned()),
            PrHit::Header => Some("header".to_owned()),
            PrHit::Retry => Some("state".to_owned()),
            PrHit::ChecksToggle | PrHit::Group(_) => Some("checks".to_owned()),
            PrHit::ActivityToggle => Some("activity".to_owned()),
            PrHit::Entry { id, .. } | PrHit::Kebab { key: id, .. } => {
                self.region_owners.get(id).cloned()
            }
            PrHit::Launch(_) => self
                .parts
                .iter()
                .find(|(key, part)| {
                    (key.starts_with("check:") || key.starts_with("entry:"))
                        && part.layer.owns_hit(hit)
                })
                .map(|(key, _)| key.clone()),
        };
        if let Some(key) = key {
            self.dirty(&key);
        }
    }

    pub fn invalidate(&mut self, cx: &mut Cx) {
        for key in self.dirty_parts.drain() {
            if let Some(part) = self.parts.get(&key) {
                part.layer.invalidate(cx);
            }
        }
    }

    pub fn invalidate_media(&mut self, _cx: &mut Cx) {
        // images::image and Markdown's Draw::result_owner register exact lists.
    }
    pub fn new(cx: &mut Cx, ui: &UiContext, store: &mut GitStore, target: PanelTarget) -> Self {
        store.acquire_checkout(cx, ui, &target.server_id, &target.cwd);
        let pane = PrPane::new(&target.server_id, &target.cwd, store);
        Self {
            target,
            pane,
            core: ui.core.clone(),
            overlay: OverlayHost::default(),
            scroll: 0.0,
            content: 0.0,
            viewport: Rect::default(),
            checks_scroll: 0.0,
            checks_area: Rect::default(),
            checks_content: 0.0,
            checks_height: 0.0,
            hits: Hits::default(),
            regions: Vec::new(),
            hovered: None,
            hovered_region: None,
            pressed: None,
            touch_scroll: crate::common::widgets::touch_scroll(),
            bodies: HashMap::new(),
            body_rects: Vec::new(),
            body_hovered: None,
            body_pressed: None,
            owner: Area::Empty,
            selection: None,
            handles: None,
            body_bar_drag: None,
            look: None,
            heights: HashMap::new(),
            parts: HashMap::new(),
            dirty_parts: HashSet::new(),
            region_owners: HashMap::new(),
            visible_parts: HashSet::new(),
            checkout_revision: None,
            presentation: None,
            pane_presentation: None,
            activity_revision: 0,
            checks_revision: 0,
            toolbar_presentation: None,
            timeline_entries: Vec::new(),
            timeline_counts: (0, 0, 0),
            timeline_entries_key: None,
            child_parts: Vec::new(),
            check_index: 0,
            images_pending: false,
        }
    }

    pub fn dispose(&mut self, store: &mut GitStore) {
        self.pane.suspend(&self.core);
        self.checkout_revision = None;
        store.release_checkout(&self.target.server_id, &self.target.cwd);
    }

    pub fn close_overlay(&mut self, cx: &mut Cx) {
        self.pane.stop_timers(cx);
        self.overlay.close(cx);
        self.cancel_gesture(cx);
        cx.clear_key_focus_if(self.owner);
        self.invalidate(cx);
    }

    fn refreshing(&self, store: &GitStore) -> bool {
        store.action_status(&self.target.server_id, &self.target.cwd, "refresh")
            == super::policy::ActionStatus::Pending
    }

    /// Original `useCheckoutGitActionsStore.refresh` (also the error state's retry).
    fn refresh(&self, cx: &mut Cx, store: &mut GitStore) {
        if self.refreshing(store) {
            return;
        }
        store.run_action(
            cx,
            &self.target.server_id,
            &self.target.cwd,
            "refresh",
            vec![("checkout.refresh.request", serde_json::json!({}))],
            "workspace.git.diff.failedRefresh",
            None,
        );
    }

    /// Applies an event to the pane state; returns true when a redraw is due.
    pub fn process(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        ui: &UiContext,
        store: &mut GitStore,
    ) -> bool {
        let pane_changed = self.pane.process(cx, event, ui, store);
        let state = store.checkout(&self.target.server_id, &self.target.cwd);
        let revision = state.map(|state| state.pr_revision).unwrap_or(0);
        let presentation = (
            host::connected(ui, &self.target.server_id),
            state.is_some_and(|state| state.pr_loading),
            state.is_some_and(|state| state.pr_error.is_some()),
        );
        if self.checkout_revision != Some(revision) || self.presentation != Some(presentation) {
            self.checkout_revision = Some(revision);
            self.presentation = Some(presentation);
            self.checks_revision = self.checks_revision.wrapping_add(1);
            for key in ["state", "header", "checks"] {
                self.dirty(key);
            }
        }
        // PrPane owns the request identities. Only a pane mutation needs these
        // content keys; pointer events and animation never traverse response data.
        if pane_changed {
            let next = (
                crate::common::layer::inputs((&self.pane.timeline, self.pane.timeline_fetching)),
                crate::common::layer::inputs((
                    &self.pane.pipeline,
                    &self.pane.pipeline_error,
                    self.pane.pipeline_loading,
                )),
            );
            if self.pane_presentation.is_none_or(|old| old.0 != next.0) {
                self.activity_revision = self.activity_revision.wrapping_add(1);
                self.dirty("activity");
            }
            if self.pane_presentation.is_none_or(|old| old.1 != next.1) {
                self.checks_revision = self.checks_revision.wrapping_add(1);
                self.dirty("checks");
            }
            self.pane_presentation = Some(next);
        }
        let toolbar = (
            self.refreshing(store),
            host::supports(ui, &self.target.server_id, "checkoutRefresh"),
        );
        if self.toolbar_presentation != Some(toolbar) {
            self.toolbar_presentation = Some(toolbar);
            self.dirty("toolbar");
        }
        !self.dirty_parts.is_empty()
    }

    fn draw_point(&self, cx: &Cx, abs: DVec2) -> DVec2 {
        let (shift, _) = cx.text_selection_viewport(self.owner, self.viewport.pos, self.viewport);
        abs - shift
    }

    /// The body under `abs` among those drawn this frame.
    fn body_at(&self, abs: DVec2) -> Option<String> {
        self.body_rects
            .iter()
            .rev()
            .find(|(_, r)| r.contains(abs))
            .map(|(key, _)| key.clone())
    }

    fn scroll_body(&mut self, position: DVec2, delta: DVec2) -> bool {
        let Some(key) = self.body_at(position) else {
            return false;
        };
        let Some(body) = self.bodies.get_mut(&key) else {
            return false;
        };
        let changed = body.scroll(position - body.canvas.origin, delta);
        if changed {
            self.dirty(&format!("body:{key}"));
        }
        changed
    }

    fn clear_selection(&mut self, cx: &mut Cx) {
        let Some(mut selection) = self.selection.take() else {
            return;
        };
        selection.drag.finish(cx);
        if let Some(handles) = &mut self.handles {
            handles.cancel(cx);
        }
        cx.clear_text_selection(self.owner);
        if let Some(body) = self.bodies.get_mut(&selection.key) {
            body.canvas.selection = None;
            self.dirty_parts.insert(format!("body:{}", selection.key));
        }
    }

    fn cancel_gesture(&mut self, cx: &mut Cx) {
        self.clear_selection(cx);
        self.touch_scroll.reset();
        self.pressed = None;
        self.body_pressed = None;
        if let Some((key, _)) = self.body_bar_drag.take()
            && let Some(body) = self.bodies.get_mut(&key)
        {
            body.state.dragging_bar = None;
            self.dirty_parts.insert(format!("body:{key}"));
        }
    }

    fn begin_selection(
        &mut self,
        cx: &mut Cx,
        mut selection: BodySelection,
        abs: DVec2,
        offset: usize,
        unit: TextSelectionUnit,
        shift: bool,
    ) {
        let previous = self.bodies[&selection.key].canvas.selection;
        self.clear_selection(cx);
        self.touch_scroll.reset();
        self.body_pressed = None;
        self.pressed = None;
        let canvas = &mut self.bodies.get_mut(&selection.key).unwrap().canvas;
        canvas.selection = previous;
        selection.begin(canvas, abs, offset, unit, shift);
        cx.claim_text_selection(self.owner);
        self.dirty_parts.insert(format!("body:{}", selection.key));
        self.selection = Some(selection);
    }

    /// Use the same clipped viewport for pointer motion, held edge frames
    /// and handle drags. Re-hit the stationary point after Markdown relayout.
    fn move_selection(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        pointer: Option<DVec2>,
        handle: Option<TextHandleAction>,
    ) -> bool {
        let Some(selection) = &mut self.selection else {
            return false;
        };
        let Some(body) = self.bodies.get_mut(&selection.key) else {
            return false;
        };
        let endpoint = handle.map(|action| action.endpoint);
        let viewport = body.canvas.selection_viewport(self.viewport, endpoint);
        let (shift, viewport) = cx.text_selection_viewport(self.owner, self.viewport.pos, viewport);
        let (point, delta) = if let Some(action) = handle {
            let end = viewport.pos + viewport.size;
            (
                dvec2(
                    action.abs.x.max(viewport.pos.x).min(end.x),
                    action.abs.y.max(viewport.pos.y).min(end.y),
                ),
                action.scroll,
            )
        } else if let Some(abs) = pointer {
            let Some(point) = selection.drag.pointer(cx, abs, viewport) else {
                return false;
            };
            (point, DVec2::default())
        } else {
            let Some(frame) = selection.drag.frame(cx, event, viewport) else {
                return false;
            };
            frame
        };
        let point = point - shift;
        selection.show_actions = false;
        let changed = selection.extend(&mut body.canvas, point, endpoint);
        let mut moved = false;
        if delta != DVec2::default() {
            let rel = point - body.canvas.origin;
            if (delta.x != 0.0 && body.canvas.scroll_region_at(rel, false).is_some())
                || (delta.y != 0.0 && body.canvas.scroll_region_at(rel, true).is_some())
            {
                moved = body.scroll(rel, delta);
            } else if let Some((_, row)) = self
                .body_rects
                .iter()
                .find(|(key, _)| key == &selection.key)
            {
                let dy = row_scroll_delta(row.translate(shift), viewport, delta.y);
                let max = (self.content - self.viewport.size.y).max(0.0);
                moved = self.touch_scroll.apply_delta(&mut self.scroll, dy, max);
            }
            if !moved {
                selection.drag.stop_scroll();
            }
        }
        if moved || selection.rehit.is_some() {
            selection.rehit = Some((point, endpoint));
        }
        if moved || changed {
            self.dirty_parts.insert(format!("body:{}", selection.key));
        }
        moved || changed
    }

    fn handle_selection(&mut self, cx: &mut Cx, event: &Event, action: TextHandleAction) {
        self.touch_scroll.reset();
        self.pressed = None;
        self.body_pressed = None;
        let Some(selection) = &mut self.selection else {
            return;
        };
        selection.drag.finish(cx);
        selection.uid = None;
        selection.handle = matches!(action.phase, TextHandlePhase::Start | TextHandlePhase::Move)
            .then_some(action.endpoint);
        selection.show_actions = false;
        self.dirty_parts.insert(format!("body:{}", selection.key));
        if action.phase == TextHandlePhase::Cancel {
            selection.rehit = None;
            return;
        }
        self.move_selection(cx, event, None, Some(action));
        if action.phase == TextHandlePhase::End
            && let Some(selection) = &mut self.selection
        {
            selection.show_actions = true;
        }
    }

    /// Pointer input over Markdown bodies (original `PsessMarkdown` inside a
    /// `SelectionArea`): link taps, code copy glyphs, drag / double / triple
    /// tap selection, copy. Returns `Some(redraw)` when a body took the event.
    fn body_event(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        hit: &Hit,
        ui: &mut UiContext,
    ) -> Option<bool> {
        match hit {
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => {
                let point = self.draw_point(cx, e.abs);
                let key = self.body_at(point);
                let mut changed = key != self.body_hovered;
                if let Some(previous) = self.body_hovered.take()
                    && key.as_ref() != Some(&previous)
                    && let Some(body) = self.bodies.get_mut(&previous)
                {
                    body.state.hovered = false;
                    body.state.hover_hit = None;
                    body.state.hover_link = None;
                    self.dirty_parts.insert(format!("body:{previous}"));
                }
                self.body_hovered = key.clone();
                let key = key?;
                let body = self.bodies.get_mut(&key)?;
                let (hover_hit, hover_link) = match body.canvas.hit_at(point - body.canvas.origin) {
                    Some(HitTarget::Link { href, .. }) => (None, Some(href.clone())),
                    Some(target) => (Some(hover_key(target)), None),
                    None => (None, None),
                };
                let hand = hover_hit.is_some() || hover_link.is_some();
                let body_changed = body.state.hover_hit != hover_hit
                    || body.state.hover_link != hover_link
                    || !body.state.hovered;
                body.state.hovered = true;
                body.state.hover_hit = hover_hit;
                body.state.hover_link = hover_link;
                if body_changed {
                    self.dirty_parts.insert(format!("body:{key}"));
                }
                changed |= body_changed;
                cx.set_cursor(if hand {
                    MouseCursor::Hand
                } else {
                    MouseCursor::Text
                });
                // Region hover (kebab reveal) still applies under a body.
                let region = self
                    .regions
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(point))
                    .map(|(_, id)| id.clone());
                changed |= region != self.hovered_region || self.hovered.is_some();
                if self.hovered.is_some() {
                    tooltip_at(ui, None, Rect::default(), 0.3);
                }
                self.hovered_region = region;
                self.hovered = None;
                Some(changed)
            }
            Hit::FingerHoverOut(_) => {
                if let Some(previous) = self.body_hovered.take()
                    && let Some(body) = self.bodies.get_mut(&previous)
                {
                    body.state.hovered = false;
                    body.state.hover_hit = None;
                    body.state.hover_link = None;
                    self.dirty_parts.insert(format!("body:{previous}"));
                }
                None
            }
            Hit::FingerDown(e) => {
                self.pressed = None;
                self.body_pressed = None;
                let point = self.draw_point(cx, e.abs);
                let Some(key) = self.body_at(point) else {
                    self.clear_selection(cx);
                    return None;
                };
                let body = self.bodies.get_mut(&key)?;
                let canvas = &body.canvas;
                let rel = point - canvas.origin;
                let target = canvas.hit_at(rel);
                if !e.device.is_primary_hit() {
                    if !TextInteraction::is_mobile()
                        && e.mouse_button().is_some_and(|b| b.is_secondary())
                        && let Some(offset) = canvas.offset_at(rel)
                    {
                        let keep = canvas.selection_rects().iter().any(|r| r.contains(point));
                        if !keep {
                            self.clear_selection(cx);
                            self.bodies.get_mut(&key)?.canvas.selection = Some((offset, offset));
                            self.selection = Some(BodySelection {
                                key: key.clone(),
                                ..Default::default()
                            });
                        }
                        cx.claim_text_selection(self.owner);
                        cx.show_text_context_menu(
                            self.owner,
                            e.abs,
                            BodySelection::capabilities(&self.bodies[&key].canvas),
                        );
                        self.dirty_parts.insert(format!("body:{key}"));
                        return Some(true);
                    }
                    return Some(false);
                }
                if let Some(target) = target
                    && let Some(drag) = BarDrag::press(target, rel, &mut body.state)
                {
                    self.dirty_parts.insert(format!("body:{key}"));
                    self.body_bar_drag = Some((key, drag));
                    self.clear_selection(cx);
                    self.touch_scroll.reset();
                    return Some(true);
                }
                let unit = TextSelectionUnit::from_taps(e.tap_count);
                let link = target.is_some_and(HitTarget::is_link);
                if e.device.is_touch()
                    || target.is_some()
                        && (!link || (!e.modifiers.shift && unit == TextSelectionUnit::Character))
                {
                    self.body_pressed = Some(BodyPress {
                        key,
                        uid: e.device.touch_uid(),
                        target: target.cloned(),
                        link_offset: if link && !e.device.is_touch() {
                            canvas.offset_at(rel)
                        } else {
                            None
                        },
                    });
                    if !e.device.is_touch() {
                        self.clear_selection(cx);
                    }
                    return Some(false);
                }
                let offset = canvas.offset_at(rel)?;
                self.begin_selection(
                    cx,
                    BodySelection {
                        key,
                        ..Default::default()
                    },
                    e.abs,
                    offset,
                    unit,
                    e.modifiers.shift,
                );
                Some(true)
            }
            Hit::FingerLongPress(e) => {
                let press = self.body_pressed.as_ref()?;
                let uid = press.uid?;
                let point = self.draw_point(cx, e.abs);
                if e.device.touch_uid() != Some(uid)
                    || self.body_at(point).as_ref() != Some(&press.key)
                    || press
                        .target
                        .as_ref()
                        .is_some_and(|target| !target.is_link())
                {
                    return Some(false);
                }
                let canvas = &self.bodies.get(&press.key)?.canvas;
                let offset = canvas.offset_at(point - canvas.origin)?;
                let key = self.body_pressed.take()?.key;
                self.begin_selection(
                    cx,
                    BodySelection {
                        key,
                        uid: Some(uid),
                        ..Default::default()
                    },
                    e.abs,
                    offset,
                    TextSelectionUnit::Word,
                    false,
                );
                Some(true)
            }
            Hit::FingerMove(e) => {
                if self.body_pressed.is_some() {
                    let point = self.draw_point(cx, e.abs);
                    let press = self.body_pressed.as_mut()?;
                    let canvas = &self.bodies.get(&press.key)?.canvas;
                    let inside = e.is_over
                        && self
                            .body_rects
                            .iter()
                            .any(|(key, r)| key == &press.key && r.contains(point));
                    let distance = e.move_distance();
                    if !press.track(inside, canvas.hit_at(point - canvas.origin), distance) {
                        self.body_pressed = None;
                        return Some(false);
                    }
                    let Some(offset) = press.link_offset.filter(|_| distance >= TAP_COUNT_DISTANCE)
                    else {
                        return Some(false);
                    };
                    let key = self.body_pressed.take()?.key;
                    self.begin_selection(
                        cx,
                        BodySelection {
                            key,
                            ..Default::default()
                        },
                        e.abs_start,
                        offset,
                        TextSelectionUnit::Character,
                        false,
                    );
                }
                let selection = self
                    .selection
                    .as_ref()
                    .filter(|selection| selection.drag.is_active())?;
                if let (Some(uid), Event::TouchUpdate(update)) = (selection.uid, event)
                    && let Some(touch) = update.touches.iter().find(|touch| touch.uid == uid)
                {
                    touch.handled.set(self.owner);
                }
                Some(self.move_selection(cx, event, Some(e.abs), None))
            }
            Hit::FingerUp(e) => {
                if let Some(selection) = &mut self.selection
                    && selection.drag.is_active()
                {
                    selection.release(cx, &self.bodies[&selection.key].canvas);
                    if selection.show_actions {
                        self.dirty_parts.insert(format!("body:{}", selection.key));
                    }
                    return Some(selection.show_actions);
                }
                let press = self.body_pressed.take()?;
                let point = self.draw_point(cx, e.abs);
                if !e.is_over
                    || !e.device.is_primary_hit()
                    || e.has_long_press_occurred
                    || e.tap_cancelled
                    || (e.abs - e.abs_start).length() >= TAP_COUNT_DISTANCE
                    || (e.device.is_touch() && !e.was_tap())
                    || self.body_at(point).as_ref() != Some(&press.key)
                {
                    return Some(false);
                }
                self.clear_selection(cx);
                if let Some(target) = press.target
                    && let Some(body) = self.bodies.get_mut(&press.key)
                    && body.canvas.hit_at(point - body.canvas.origin) == Some(&target)
                {
                    self.dirty_parts.insert(format!("body:{}", press.key));
                    if crate::features::timeline::mermaid::tap(&mut body.state, &target) {
                        return Some(true);
                    }
                    match target {
                        HitTarget::Link { href, .. } => launch(ui, &href),
                        HitTarget::Toggle(key) => body.state.toggle(&key),
                        HitTarget::Copy { key, text } => {
                            cx.copy_to_clipboard(&text);
                            body.state.copied.insert(key, std::time::Instant::now());
                        }
                        _ => {}
                    }
                }
                Some(true)
            }
            Hit::FingerScroll(e) => self
                .scroll_body(self.draw_point(cx, e.abs), e.scroll)
                .then_some(true),
            Hit::TextCopy(ce) => {
                let selection = self.selection.as_ref()?;
                let text = self.bodies.get(&selection.key)?.canvas.selected_text()?;
                *ce.response.borrow_mut() = Some(text);
                Some(false)
            }
            Hit::KeyDown(ke)
                if ke.key_code == KeyCode::KeyA && TextInteraction::shortcut(ke.modifiers) =>
            {
                let selection = self.selection.as_mut()?;
                selection.drag.finish(cx);
                selection.uid = None;
                selection.rehit = None;
                let canvas = &mut self.bodies.get_mut(&selection.key)?.canvas;
                canvas.selection = Some((0, canvas.source_len()));
                selection.show_actions = TextInteraction::is_mobile();
                cx.claim_text_selection(self.owner);
                self.dirty_parts.insert(format!("body:{}", selection.key));
                Some(true)
            }
            _ => None,
        }
    }

    /// Answers of the activity / thread menus (shared overlays).
    pub fn handle_overlay(&mut self, ui: &mut UiContext) -> bool {
        match self.overlay.poll() {
            Some(OverlayResult::Chose(PrPurpose::Activity { body, url }, value)) => {
                if value == "copy" {
                    ui.push(UiEffect::CopyText {
                        text: body,
                        toast: None,
                    });
                } else {
                    launch(ui, &url);
                }
                true
            }
            Some(OverlayResult::Chose(PrPurpose::Thread { url }, _)) => {
                launch(ui, &url);
                true
            }
            Some(_) => true,
            None => false,
        }
    }

    pub fn handle_pointer(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        area: Area,
        ui: &mut UiContext,
        store: &mut GitStore,
    ) -> bool {
        let hit = event.hits(cx, area);
        let hovered = self.hovered.clone();
        let region = self.hovered_region.clone();
        let scroll = self.scroll;
        let checks_scroll = self.checks_scroll;
        let changed = self.pointer_event(cx, event, hit, area, ui, store);
        if hovered != self.hovered || region != self.hovered_region {
            self.dirty_hit(hovered.as_ref());
            let next = self.hovered.clone();
            self.dirty_hit(next.as_ref());
            for region in [region.as_ref(), self.hovered_region.as_ref()]
                .into_iter()
                .flatten()
            {
                if let Some(owner) = self.region_owners.get(region) {
                    self.dirty_parts.insert(owner.clone());
                }
            }
        }
        if self.scroll != scroll {
            self.dirty_parts.extend(
                self.parts
                    .keys()
                    .filter(|key| key.as_str() != "background")
                    .cloned(),
            );
        } else if self.checks_scroll != checks_scroll {
            self.dirty("checks");
        }
        self.invalidate(cx);
        changed
    }

    fn pointer_event(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        hit: Hit,
        area: Area,
        ui: &mut UiContext,
        store: &mut GitStore,
    ) -> bool {
        if !area.is_valid(cx)
            || area != self.owner
            || matches!(hit, Hit::KeyFocusLost(_))
            || matches!(
                event,
                Event::Pause | Event::AppLostFocus | Event::Background | Event::Shutdown
            )
            || matches!(event, Event::TouchUpdate(update) if update.cancelled)
        {
            self.cancel_gesture(cx);
            return !self.dirty_parts.is_empty();
        }
        if let Some(action) = self
            .handles
            .as_mut()
            .and_then(|handles| handles.handle_event(cx, event, area))
        {
            self.handle_selection(cx, event, action);
            return true;
        }
        if matches!(event, Event::MouseLeave(_))
            && let Some(press) = &mut self.body_pressed
            && press.uid.is_none()
            && !press.track(false, None, 0.0)
        {
            self.body_pressed = None;
        }
        let drag = self
            .selection
            .as_ref()
            .filter(|selection| selection.drag.is_active());
        let uid = drag
            .and_then(|selection| selection.uid)
            .or_else(|| self.body_pressed.as_ref()?.uid);
        match &hit {
            Hit::FingerDown(_)
                if drag.is_some()
                    || self.body_pressed.is_some()
                    || self.body_bar_drag.is_some() =>
            {
                return false;
            }
            Hit::FingerMove(e)
                if (drag.is_some() || self.body_pressed.is_some())
                    && e.device.touch_uid() != uid =>
            {
                return false;
            }
            Hit::FingerUp(e)
                if (drag.is_some() || self.body_pressed.is_some())
                    && e.device.touch_uid() != uid =>
            {
                return false;
            }
            _ => {}
        }
        if drag.is_some() && matches!(event, Event::NextFrame(_)) {
            return self.move_selection(cx, event, None, None);
        }
        if let Some((key, drag)) = self.body_bar_drag.clone() {
            match &hit {
                Hit::FingerMove(e) => {
                    if let (DigitDevice::Touch { uid }, Event::TouchUpdate(update)) =
                        (&e.device, event)
                        && let Some(touch) = update.touches.iter().find(|touch| touch.uid == *uid)
                    {
                        touch.handled.set(area);
                    }
                    let point = self.draw_point(cx, e.abs);
                    if let Some(body) = self.bodies.get_mut(&key) {
                        drag.drag_to(point - body.canvas.origin, &mut body.state);
                    }
                    self.dirty(&format!("body:{key}"));
                    return true;
                }
                Hit::FingerUp(_) => {
                    self.body_bar_drag = None;
                    if let Some(body) = self.bodies.get_mut(&key) {
                        body.state.dragging_bar = None;
                    }
                    self.dirty(&format!("body:{key}"));
                    return true;
                }
                _ => {}
            }
        }
        let pan = self.touch_scroll.handle_event(cx, event, &hit);
        if let Some(dy) = pan {
            self.pressed = None;
            self.body_pressed = None;
            let origin = self.draw_point(cx, self.touch_scroll.origin());
            return self.scroll_body(origin, dvec2(0.0, dy)) || self.scroll_at(origin, dy, false);
        }
        if let Some(redraw) = self.body_event(cx, event, &hit, ui) {
            return redraw;
        }
        match hit {
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => {
                let (anchor, hovered) = self
                    .hits
                    .find(e.abs)
                    .map(|(anchor, hit)| (anchor, Some(hit)))
                    .unwrap_or_default();
                let region = self
                    .regions
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(e.abs))
                    .map(|(_, id)| id.clone());
                if hovered != self.hovered || region != self.hovered_region {
                    cx.set_cursor(if hovered.is_some() {
                        MouseCursor::Hand
                    } else {
                        MouseCursor::Default
                    });
                    if hovered != self.hovered {
                        // Original refresh Tooltip: "Refreshing…" or "Refresh <forge> state".
                        let tip = (hovered == Some(PrHit::Refresh)).then(|| {
                            if self.refreshing(store) {
                                t("workspace.git.diff.refreshing")
                            } else {
                                tr(
                                    "workspace.git.diff.refreshState",
                                    &[("brand", forge_brand(store, &self.target))],
                                )
                            }
                        });
                        tooltip_at(ui, tip.as_deref(), anchor, 0.3);
                    }
                    self.hovered = hovered;
                    self.hovered_region = region;
                    return true;
                }
            }
            Hit::FingerHoverOut(_) => {
                let hovered = self.hovered.take().is_some();
                if hovered {
                    tooltip_at(ui, None, Rect::default(), 0.3);
                }
                return self.hovered_region.take().is_some() || hovered;
            }
            Hit::FingerScroll(e) => return self.scroll_at(e.abs, e.scroll.y, true),
            Hit::FingerDown(e) if e.device.is_primary_hit() => {
                tooltip_at(ui, None, Rect::default(), 0.3);
                self.pressed = self.hits.find(e.abs).map(|(_, hit)| hit);
            }
            Hit::FingerUp(e) => {
                let pressed = self.pressed.take();
                if !e.is_over || (e.device.is_touch() && !e.was_tap()) {
                    return false;
                }
                let Some((anchor, hit)) = self.hits.find(e.abs) else {
                    return false;
                };
                if pressed.as_ref() != Some(&hit) {
                    return false;
                }
                self.dirty_hit(Some(&hit));
                self.activate(cx, ui, store, hit, anchor);
                return true;
            }
            _ => {}
        }
        false
    }

    fn scroll_at(&mut self, point: DVec2, delta: f64, wheel: bool) -> bool {
        // The bound is the list's own viewport, not its (possibly view-clipped) pointer region,
        // matching the draw clamp so a wheel at either end reaches the outer scroll.
        let max = (self.checks_content - self.checks_height).max(0.0);
        if self.checks_area.contains(point) && max > 0.0 {
            let changed = self
                .touch_scroll
                .apply_delta(&mut self.checks_scroll, delta, max);
            if changed || !wheel {
                return changed;
            }
        }
        let max = (self.content - self.viewport.size.y).max(0.0);
        self.touch_scroll.apply_delta(&mut self.scroll, delta, max)
    }

    fn activate(
        &mut self,
        cx: &mut Cx,
        ui: &mut UiContext,
        store: &mut GitStore,
        hit: PrHit,
        anchor: Rect,
    ) {
        let status = pr_status(store.checkout(&self.target.server_id, &self.target.cwd)).clone();
        let number = pull_request_number(&status);
        match hit {
            PrHit::ViewPr | PrHit::Header => launch(ui, text(&status, "url")),
            PrHit::Refresh | PrHit::Retry => self.refresh(cx, store),
            PrHit::ChecksToggle => self.pane.toggle_checks(cx, ui, store),
            PrHit::Group(group) => self.pane.toggle_group(group),
            PrHit::Launch(url) => launch(ui, &url),
            PrHit::ActivityToggle => {
                self.pane.activity_open = !self.pane.activity_open;
                self.pane.sync(cx, ui, store);
            }
            PrHit::Entry {
                id,
                default_collapsed,
            } => self.pane.toggle_entry(number, &id, default_collapsed),
            PrHit::Kebab {
                body, url, thread, ..
            } => {
                let brand = forge_brand(store, &self.target);
                let open = MenuEntry::Item(
                    MenuItem::new(
                        "open",
                        tr("workspace.git.pr.actions.openOn", &[("brand", brand)]),
                    )
                    .icon("external-link"),
                );
                let (purpose, entries) = if thread {
                    (PrPurpose::Thread { url }, vec![open])
                } else {
                    let mut entries = Vec::new();
                    if !body.trim().is_empty() {
                        entries.push(MenuEntry::Item(
                            MenuItem::new("copy", t("common.actions.copy")).icon("copy"),
                        ));
                    }
                    entries.push(open);
                    (PrPurpose::Activity { body, url }, entries)
                };
                self.overlay.open(Overlay {
                    purpose,
                    kind: OverlayKind::Menu {
                        title: None,
                        anchor,
                        align_end: true,
                        width: Some(200.0),
                        entries,
                    },
                });
                self.overlay.flush(ui);
            }
        }
    }
}

/// Original `_forgeBrand`.
fn forge_brand(store: &GitStore, target: &PanelTarget) -> String {
    let forge = store
        .checkout(&target.server_id, &target.cwd)
        .and_then(|s| s.pr_payload.as_ref())
        .map(|p| text(p, "forge").to_owned())
        .unwrap_or_default();
    match forge.as_str() {
        "gitlab" => "GitLab",
        "gitea" => "Gitea",
        "forgejo" => "Forgejo",
        "codeberg" => "Codeberg",
        _ => "GitHub",
    }
    .to_owned()
}

/// Layout cursor: draws only what intersects the viewport, always advances.
struct Cursor {
    y: f64,
    left: f64,
    width: f64,
    view: Rect,
}

impl Cursor {
    fn visible(&self, top: f64, height: f64) -> bool {
        top + height >= self.view.pos.y && top <= self.view.pos.y + self.view.size.y
    }
}

impl PrView {
    /// Original `resolvePullRequestContentState` + pane drawing.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        cx: &mut Cx2d,
        ui: &UiContext,
        store: &GitStore,
        paint: &mut GitPaint,
        area: Rect,
        kit: &mut ChatKit,
        owner: Area,
    ) {
        let colors = palette();
        self.owner = owner;
        if self.selection.is_some() && !cx.has_key_focus(owner) {
            self.cancel_gesture(cx);
            self.invalidate(cx);
        }
        self.hits.clear();
        self.visible_parts.clear();
        self.regions.clear();
        self.region_owners.clear();
        self.images_pending = false;
        self.viewport = area;
        self.retain(cx, paint, "background", area, 0, |_, cx, paint| {
            paint.fill(cx, area, colors.sidebar);
            0.0
        });
        let state = store.checkout(&self.target.server_id, &self.target.cwd);
        let payload = state
            .and_then(|s| s.pr_payload.as_ref())
            .unwrap_or(&Value::Null);
        let status = pr_status(state);
        let compact = crate::common::is_compact_layout(cx);
        // `PsessMarkdown` look: runtime palette and typography; block gaps follow
        // the window's compact layout (markdownBlockGap).
        let syntax = ui
            .preference("syntaxTheme")
            .and_then(Value::as_str)
            .unwrap_or("one");
        self.look = Some(Look {
            palette: crate::theme::current_palette(),
            typo: crate::theme::current_typography(),
            compact,
            mobile: MOBILE,
            list_inset: 12.0,
            syntax: psess_highlight::SyntaxThemeId::from_name(syntax)
                .unwrap_or(psess_highlight::SyntaxThemeId::One),
        });
        self.body_rects.clear();
        // Original `_PaneError`; an offline host is not a checkout without a pull request.
        let blocked = if !host::connected(ui, &self.target.server_id) {
            Some((Some("unplug"), t("workspace.git.log.states.disconnected")))
        } else if payload.get("error").is_some_and(|e| !e.is_null())
            || payload_error(payload).is_some()
            || state.is_some_and(|s| s.pr_error.is_some())
        {
            Some((None, t("workspace.git.diff.failedRefresh")))
        } else {
            None
        };
        if let Some(number) = pull_request_number(status) {
            self.scroll = self
                .scroll
                .clamp(0.0, (self.content - area.size.y).max(0.0));
            paint.begin_clip(cx, area);
            let mut cursor = Cursor {
                y: area.pos.y - self.scroll,
                left: area.pos.x,
                width: area.size.x,
                view: area,
            };
            self.pane_content(
                cx,
                ui,
                store,
                paint,
                &mut cursor,
                payload,
                status,
                number,
                kit,
                compact,
            );
            self.content = cursor.y + self.scroll - area.pos.y;
            paint.end_clip(cx);
        } else {
            self.checks_area = Rect::default();
            let loading = state.is_some_and(|s| s.pr_loading);
            let inputs = crate::common::layer::inputs((&blocked, loading, compact));
            self.retain(cx, paint, "state", area, inputs, |view, cx, paint| {
                if let Some((icon, message)) = blocked {
                    let size = ui_px(12.0);
                    let center = area.center();
                    if let Some(icon) = icon {
                        paint.icon(
                            cx,
                            icon,
                            24.0,
                            colors.muted,
                            dvec2(center.x, center.y - 56.0),
                        );
                    }
                    let width = paint
                        .measure(cx, Font::Regular, size, &message)
                        .x
                        .min(area.size.x - 32.0);
                    paint.text_wrapped(
                        cx,
                        Font::Regular,
                        size,
                        colors.muted,
                        dvec2(center.x - width / 2.0, center.y - 24.0),
                        &message,
                        area.size.x - 32.0,
                    );
                    let label = t("common.actions.retry");
                    let width = super::chrome::measure_button(
                        cx,
                        paint,
                        &label,
                        true,
                        super::chrome::ButtonSize::Xs,
                        compact,
                    );
                    let button = rect(
                        center.x - width / 2.0,
                        center.y,
                        width,
                        super::chrome::button_height(super::chrome::ButtonSize::Xs, compact),
                    );
                    let hovered = view.hovered == Some(PrHit::Retry);
                    super::chrome::button(
                        cx,
                        paint,
                        button,
                        &label,
                        Some("rotate-cw"),
                        super::chrome::ButtonVariant::Ghost,
                        super::chrome::ButtonSize::Xs,
                        compact,
                        true,
                        hovered,
                    );
                    view.hits.push(button, PrHit::Retry);
                } else if loading {
                    view.skeleton(cx, paint, area);
                } else {
                    // Original `_PaneEmpty`.
                    let center = area.center();
                    let inner = area.size.x - 48.0;
                    let size = ui_px(14.0);
                    for (index, (key, color)) in [
                        ("panels.pullRequest.emptyTitle", colors.foreground),
                        ("panels.pullRequest.emptyDescription", colors.muted),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let copy = t(key);
                        let width = paint.measure(cx, Font::Regular, size, &copy).x.min(inner);
                        paint.text_wrapped(
                            cx,
                            Font::Regular,
                            size,
                            color,
                            dvec2(
                                center.x - width / 2.0,
                                center.y - 20.0 + index as f64 * 28.0,
                            ),
                            &copy,
                            inner,
                        );
                    }
                }
                0.0
            });
        }
        self.parts.retain(|key, _| self.visible_parts.contains(key));
        let missing = |key: &str| !self.visible_parts.contains(&format!("body:{key}"));
        if self.selection.as_ref().is_some_and(|s| missing(&s.key))
            || self
                .body_pressed
                .as_ref()
                .is_some_and(|press| missing(&press.key))
            || self
                .body_bar_drag
                .as_ref()
                .is_some_and(|(key, _)| missing(key))
        {
            self.cancel_gesture(cx);
        }
        self.draw_selection(cx);
    }

    fn draw_selection(&mut self, cx: &mut Cx2d) {
        if !TextInteraction::is_mobile() {
            return;
        }
        let Some(selection) = &mut self.selection else {
            return;
        };
        let canvas = &self.bodies[&selection.key].canvas;
        let Some((anchor, cursor)) = canvas.selection else {
            return;
        };
        let visible = self.body_rects.iter().any(|(key, _)| key == &selection.key);
        let handles = self
            .handles
            .get_or_insert_with(|| TextSelectionHandles::new(cx));
        if visible {
            let a = canvas
                .caret_rect(anchor, anchor <= cursor)
                .unwrap_or_default();
            let b = canvas
                .caret_rect(cursor, cursor < anchor)
                .unwrap_or_default();
            let viewport = canvas.selection_viewport(self.viewport, selection.handle);
            handles.draw(cx, self.owner, viewport, a, b, anchor == cursor, false);
        } else {
            handles.cancel(cx);
        }
        if !handles.is_dragging() && (selection.show_actions || cx.text_actions_active(self.owner))
        {
            selection.show_actions = false;
            let highlight = if visible {
                selection.highlight
            } else {
                Area::Empty
            };
            cx.show_text_actions_for_area(
                self.owner,
                highlight,
                BodySelection::capabilities(canvas),
            );
        }
    }

    /// Original `_PaneSkeleton`.
    fn skeleton(&mut self, cx: &mut Cx2d, paint: &mut GitPaint, area: Rect) {
        let colors = palette();
        let fill = colors.surface2;
        let x = area.pos.x;
        let w = area.size.x;
        let mut y = area.pos.y + 16.0;
        paint.pulse(cx, rect(x + 16.0, y, (w - 32.0) * 0.75, 16.0), fill, 2.0);
        y += 24.0;
        paint.pulse(cx, rect(x + 16.0, y, (w - 32.0) * 0.4, 12.0), fill, 2.0);
        y += 28.0;
        let toolbar_area = rect(x, y, w, 36.0);
        self.retain(
            cx,
            paint,
            "skeleton_toolbar",
            toolbar_area,
            0,
            |_, cx, paint| {
                toolbar_band(cx, paint, toolbar_area, true);
                0.0
            },
        );
        paint.pulse(cx, rect(x + 12.0, y + 6.0, 96.0, 24.0), fill, 8.0);
        paint.pulse(cx, rect(x + 116.0, y + 6.0, 96.0, 24.0), fill, 8.0);
        y += 36.0 + 8.0;
        let label_area = rect(x, y, w, 32.0);
        self.retain(
            cx,
            paint,
            "skeleton_label",
            label_area,
            0,
            |_, cx, paint| {
                paint.text(
                    cx,
                    Font::Medium,
                    ui_px(12.0),
                    colors.muted,
                    dvec2(x + 12.0, label_area.pos.y + 8.0),
                    &t("workspace.git.pr.sections.checks"),
                );
                0.0
            },
        );
        y += 32.0;
        for _ in 0..3 {
            paint.pulse(cx, rect(x + 12.0, y + 9.0, 14.0, 14.0), fill, 7.0);
            paint.pulse(
                cx,
                rect(x + 34.0, y + 10.0, (w - 46.0) * 0.6, 12.0),
                fill,
                2.0,
            );
            y += 36.0;
        }
        y += 8.0;
        self.activity_skeleton(cx, paint, x, w, y);
    }

    /// Original `_ActivitySkeleton`: rows of a 20px avatar centred on a 12px + 10px text stack.
    fn activity_skeleton(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        x: f64,
        w: f64,
        mut y: f64,
    ) -> f64 {
        let fill = palette().surface2;
        for _ in 0..3 {
            paint.pulse(cx, rect(x + 12.0, y + 3.0, 20.0, 20.0), fill, 10.0);
            paint.pulse(cx, rect(x + 40.0, y, (w - 52.0) * 0.7, 12.0), fill, 2.0);
            paint.pulse(
                cx,
                rect(x + 40.0, y + 16.0, (w - 52.0) * 0.45, 10.0),
                fill,
                2.0,
            );
            y += 26.0 + 12.0;
        }
        // Column spacing sits between rows only.
        y - 12.0
    }

    #[allow(clippy::too_many_arguments)]
    fn pane_content(
        &mut self,
        cx: &mut Cx2d,
        ui: &UiContext,
        store: &GitStore,
        paint: &mut GitPaint,
        c: &mut Cursor,
        payload: &Value,
        pr: &Value,
        number: i64,
        kit: &mut ChatKit,
        compact: bool,
    ) {
        let colors = palette();
        let forge = match text(payload, "forge") {
            "" => "github",
            forge => forge,
        }
        .to_owned();
        // Toolbar.
        let toolbar_inputs = crate::common::layer::inputs((
            self.refreshing(store),
            host::supports(ui, &self.target.server_id, "checkoutRefresh"),
            compact,
        ));
        self.retain_cursor(
            cx,
            paint,
            "toolbar",
            c,
            toolbar_inputs,
            |pane, cx, paint, c| {
                let toolbar_h = 36.0_f64.max(ui_px(12.0) * 1.4 + 12.0);
                let band = rect(c.left, c.y, c.width, toolbar_h);
                toolbar_band(cx, paint, band, true);
                let center_y = band.pos.y + (toolbar_h - 1.0) / 2.0;
                let label = t("workspace.git.pr.actions.viewPullRequest");
                let label_size = ui_px(12.0);
                let view_width =
                    4.0 + 12.0 + 4.0 + paint.measure(cx, Font::Regular, label_size, &label).x + 4.0;
                let view_h = 24.0_f64.max(label_size * 1.4);
                let view = rect(
                    band.pos.x + 12.0,
                    center_y - view_h / 2.0,
                    view_width,
                    view_h,
                );
                let hovered = pane.hovered == Some(PrHit::ViewPr);
                let fg = if hovered {
                    colors.foreground
                } else {
                    colors.muted
                };
                paint.icon(
                    cx,
                    "external-link",
                    12.0,
                    fg,
                    dvec2(view.pos.x + 4.0 + 6.0, center_y),
                );
                paint.text_centered(
                    cx,
                    Font::Regular,
                    label_size,
                    fg,
                    view.pos.x + 20.0,
                    view.pos.y,
                    view_h,
                    &label,
                    view_width,
                );
                pane.hits.push_clipped(view, c.view, PrHit::ViewPr);
                if host::supports(ui, &pane.target.server_id, "checkoutRefresh") {
                    let right = band.pos.x + band.size.x - 12.0;
                    if pane.refreshing(store) {
                        paint.spinner(cx, dvec2(right - 10.0, center_y), 14.0, colors.muted);
                    } else {
                        let hovered = pane.hovered == Some(PrHit::Refresh);
                        let button = toolbar_button(
                            cx,
                            paint,
                            compact,
                            right,
                            center_y,
                            Some("rotate-cw"),
                            false,
                            true,
                            hovered,
                        );
                        pane.hits.push_clipped(
                            super::chrome::toolbar_hit(button, compact),
                            c.view,
                            PrHit::Refresh,
                        );
                    }
                }
                c.y += toolbar_h;
            },
        );
        self.retain_cursor(
            cx,
            paint,
            "header",
            c,
            self.checkout_revision.unwrap_or(0),
            |view, cx, paint, c| {
                view.header(cx, paint, c, pr, &forge);
            },
        );
        let facts = object(pr, "forgeSpecific");
        let pipeline = self.pane.gitlab_pipeline_section(ui, facts);
        let checks_inputs =
            crate::common::layer::inputs((self.checks_revision, self.pane.checks_open, pipeline));
        self.retain_cursor(
            cx,
            paint,
            "checks",
            c,
            checks_inputs,
            |view, cx, paint, c| {
                view.checks_area = Rect::default();
                view.check_index = 0;
                if pipeline {
                    view.pipeline_section(cx, paint, c, facts);
                } else {
                    view.checks_section(cx, paint, c, pr);
                }
                paint.fill(cx, rect(c.left, c.y, c.width, 1.0), colors.border);
                c.y += 1.0;
            },
        );
        // Activity.
        let entries_key = (number, self.activity_revision);
        if self.timeline_entries_key != Some(entries_key) {
            let activities: Vec<Value> = timeline_items(self.pane.timeline.as_ref(), number)
                .iter()
                .filter_map(map_activity)
                .collect();
            self.timeline_entries = build_timeline(&activities);
            self.timeline_counts = activity_counts(&activities);
            self.timeline_entries_key = Some(entries_key);
        }
        let entries = std::mem::take(&mut self.timeline_entries);
        let (approvals, changes, comments) = self.timeline_counts;
        let open = self.pane.activity_open;
        let activity_inputs = crate::common::layer::inputs((number, self.activity_revision, open));
        self.retain_cursor(
            cx,
            paint,
            "activity",
            c,
            activity_inputs,
            |view, cx, paint, c| {
                view.section_header(
                    cx,
                    paint,
                    c,
                    &t("workspace.git.pr.sections.activity"),
                    open,
                    PrHit::ActivityToggle,
                    &[
                        (approvals, Some(Check::Success), colors.success),
                        (changes, Some(Check::Failure), colors.danger),
                        (comments, None, colors.muted),
                    ],
                );
            },
        );
        if open {
            if self.pane.timeline_fetching && self.pane.timeline.is_none() {
                let area = rect(c.left, c.y, c.width, c.view.size.y);
                let top = c.y;
                c.y += self.retain(cx, paint, "activity_loading", area, 0, |view, cx, paint| {
                    view.activity_skeleton(cx, paint, c.left, c.width, top) - top
                });
            } else {
                if entries.is_empty() {
                    self.retain_cursor(
                        cx,
                        paint,
                        "activity_empty",
                        c,
                        self.activity_revision,
                        |view, cx, paint, c| {
                            view.empty_text(cx, paint, c, &t("workspace.git.pr.empty.noActivity"));
                        },
                    );
                }
                for entry in &entries {
                    let key = format!("entry:{}", entry.id());
                    let inputs = crate::common::layer::inputs((
                        number,
                        self.activity_revision,
                        self.look.map(|look| look.syntax.as_str()),
                    ));
                    self.retain_cursor(cx, paint, &key, c, inputs, |view, cx, paint, c| {
                        view.entry(cx, paint, c, entry, Some(number), kit);
                    });
                }
            }
            c.y += 12.0;
        }
        self.timeline_entries = entries;
    }

    /// Original `_Header`.
    fn header(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        c: &mut Cursor,
        pr: &Value,
        forge: &str,
    ) {
        let colors = palette();
        let top = c.y;
        let inner = c.width - 32.0;
        let base = ui_px(14.0);
        let title = format!(
            "{} {}{}",
            text(pr, "title"),
            if forge == "gitlab" { "!" } else { "#" },
            int(pr, "number")
        );
        let title_height = paint.measure_wrapped(cx, Font::Regular, base, &title, inner);
        if c.visible(top, title_height + 48.0) {
            paint.text_wrapped(
                cx,
                Font::Regular,
                base,
                colors.foreground,
                dvec2(c.left + 16.0, top + 16.0),
                &title,
                inner,
            );
        }
        let row_y = top + 16.0 + title_height + 8.0;
        let state = pr_state(pr);
        let (icon, color) = match state {
            "merged" => ("git-merge", colors.merged),
            "closed" => ("git-pull-request-closed", colors.danger),
            "draft" => ("git-pull-request-draft", colors.muted),
            _ => ("git-pull-request", colors.success),
        };
        let small = ui_px(12.0);
        let row_h = 16.0 + (small - 12.0).max(0.0) * 1.4;
        let center_y = row_y + row_h / 2.0;
        let mut x = c.left + 16.0;
        paint.icon(cx, icon, 14.0, color, dvec2(x + 7.0, center_y));
        x += 18.0;
        x += paint.text_centered(
            cx,
            Font::Regular,
            small,
            color,
            x,
            row_y,
            row_h,
            &t(&format!("workspace.git.pr.states.{state}")),
            inner,
        ) + 4.0;
        let facts = object(pr, "forgeSpecific");
        let required = if text(facts, "forge") == "gitlab" {
            int(facts, "approvalsRequired")
        } else {
            0
        };
        if required > 0 {
            let given = int(facts, "approvalsGiven");
            paint.icon(
                cx,
                "circle-check",
                11.0,
                if given >= required {
                    colors.success
                } else {
                    colors.muted
                },
                dvec2(x + 6.0, center_y),
            );
            x += 16.0;
            let copy = tr(
                "workspace.git.pr.approvals",
                &[
                    ("given", given.to_string()),
                    ("required", required.to_string()),
                ],
            );
            x += paint.text_centered(
                cx,
                Font::Regular,
                small,
                colors.muted,
                x,
                row_y,
                row_h,
                &copy,
                inner,
            ) + 4.0;
        }
        let identity = repo_identity(pr);
        let right = c.left + c.width - 16.0 - 16.0;
        if !identity.is_empty() {
            x += 4.0;
            x += paint.text_centered(
                cx,
                Font::Regular,
                small,
                colors.muted,
                x,
                row_y,
                row_h,
                &identity,
                (right - x).max(0.0),
            );
        }
        let region = rect(
            c.left,
            top,
            c.width,
            16.0 + title_height + 8.0 + row_h + 16.0,
        );
        if self.hovered == Some(PrHit::Header) {
            paint.icon(
                cx,
                "external-link",
                12.0,
                colors.muted,
                dvec2(x + 4.0 + 6.0, center_y),
            );
        }
        self.hits.push_clipped(region, c.view, PrHit::Header);
        c.y = region.pos.y + region.size.y;
    }

    /// Original `_Section` header with summary pills.
    #[allow(clippy::too_many_arguments)]
    fn section_header(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        c: &mut Cursor,
        title: &str,
        open: bool,
        hit: PrHit,
        summary: &[(usize, Option<Check>, Vec4)],
    ) {
        let colors = palette();
        let height = 32.0 + (ui_px(12.0) - 12.0).max(0.0) * 1.4;
        let band = rect(c.left, c.y, c.width, height);
        let center_y = band.pos.y + height / 2.0;
        paint.icon(
            cx,
            if open {
                "chevron-down"
            } else {
                "chevron-right"
            },
            14.0,
            colors.muted,
            dvec2(c.left + 12.0 + 7.0, center_y),
        );
        paint.text_centered(
            cx,
            Font::Medium,
            ui_px(12.0),
            colors.muted,
            c.left + 12.0 + 14.0 + 8.0,
            band.pos.y,
            height,
            title,
            c.width / 2.0,
        );
        let mut right = c.left + c.width - 12.0;
        for (count, check, color) in summary.iter().rev() {
            if *count == 0 {
                continue;
            }
            let label = count.to_string();
            let width = paint.measure(cx, Font::Regular, ui_px(12.0), &label).x;
            paint.text_centered(
                cx,
                Font::Regular,
                ui_px(12.0),
                *color,
                right - width,
                band.pos.y,
                height,
                &label,
                width + 1.0,
            );
            right -= width + 3.0;
            match check {
                Some(check) => check_icon(paint, cx, *check, 12.0, dvec2(right - 6.0, center_y)),
                None => paint.icon(
                    cx,
                    "message-square",
                    11.0,
                    colors.muted,
                    dvec2(right - 6.0, center_y),
                ),
            }
            right -= 12.0 + 8.0;
        }
        self.hits.push_clipped(band, c.view, hit);
        c.y += height;
    }

    fn empty_text(&mut self, cx: &mut Cx2d, paint: &mut GitPaint, c: &mut Cursor, copy: &str) {
        let height = paint.text_wrapped(
            cx,
            Font::Regular,
            ui_px(12.0),
            palette().muted,
            dvec2(c.left + 12.0, c.y + 8.0),
            copy,
            c.width - 24.0,
        );
        c.y += height + 16.0;
    }

    /// Original `_CheckRow`; returns its height.
    #[allow(clippy::too_many_arguments)]
    fn check_row(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        metrics: RowMetrics,
        left_pad: f64,
        icon: Check,
        name: &str,
        detail: &str,
        trailing: Option<String>,
        url: Option<String>,
        clip: Rect,
    ) {
        let key = format!("check:{}", self.check_index);
        self.check_index += 1;
        let inputs = crate::common::layer::inputs((
            self.checks_revision,
            name,
            detail,
            &trailing,
            &url,
            icon.name(),
            left_pad.to_bits(),
        ));
        self.retain(
            cx,
            paint,
            &key,
            rect(x, y, width, height),
            inputs,
            |view, cx, paint| {
                view.check_row_paint(
                    cx, paint, x, y, width, height, metrics, left_pad, icon, name, detail,
                    trailing, url, clip,
                );
                height
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn check_row_paint(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        metrics: RowMetrics,
        left_pad: f64,
        icon: Check,
        name: &str,
        detail: &str,
        trailing: Option<String>,
        url: Option<String>,
        clip: Rect,
    ) {
        let colors = palette();
        let band = rect(x, y, width, height);
        if let Some(url) = &url {
            let hit = PrHit::Launch(url.clone());
            if self.hovered == Some(hit.clone()) {
                paint.fill(cx, band, colors.sidebar_hover);
            }
            self.hits.push_clipped(band, clip, hit);
        }
        let small = TextSpec::new(Font::Regular, ui_px(12.0), colors.muted);
        let title = TextSpec::new(Font::Regular, ui_px(14.0), colors.foreground);
        let trailing_width = trailing
            .as_deref()
            .map_or(0.0, |text| paint.painter.measure(cx, small, text).x);
        let indent = (left_pad - 12.0).max(0.0);
        let slots = metrics.layout(
            rect(x + indent, y, width - indent, height),
            12.0,
            14.0,
            trailing_width,
            8.0,
        );
        if slots.leading.size.x >= 14.0 {
            check_icon(
                paint,
                cx,
                icon,
                14.0,
                dvec2(slots.leading.pos.x + 7.0, y + height * 0.5),
            );
        }
        if let Some(trailing) = trailing {
            paint
                .painter
                .text_in(cx, slots.trailing, small, &trailing, 1.0);
        }
        let name_width = if detail.is_empty() {
            slots.title.size.x
        } else {
            slots.title.size.x * 0.6
        };
        let drawn = paint.painter.text_in(
            cx,
            rect(slots.title.pos.x, y, name_width, height),
            title,
            name,
            0.0,
        );
        if !detail.is_empty() {
            let detail_left = drawn.pos.x + drawn.size.x + 8.0;
            paint.painter.text_in(
                cx,
                rect(
                    detail_left,
                    y,
                    slots.title.pos.x + slots.title.size.x - detail_left,
                    height,
                ),
                small,
                detail,
                0.0,
            );
        }
    }

    /// Original `_ChecksSection` with the checks ring.
    fn checks_section(&mut self, cx: &mut Cx2d, paint: &mut GitPaint, c: &mut Cursor, pr: &Value) {
        let colors = palette();
        let checks = pull_request_checks(pr);
        let groups = check_groups(&checks);
        let outcome = checks_outcome(&checks, &groups);
        const COPY: &str = "workspace.git.pr.checksOverview";
        let parts: Vec<String> = groups
            .iter()
            .map(|(presentation, matching)| {
                tr(
                    &format!("{COPY}.count.{}", presentation.name()),
                    &[("count", matching.len().to_string())],
                )
            })
            .collect();
        let headline = t(&format!("{COPY}.headline.{outcome}"));
        let detail = if parts.is_empty() {
            String::new()
        } else {
            let key = if checks.len() == 1 {
                format!("{COPY}.detailOne")
            } else {
                format!("{COPY}.detailMany")
            };
            tr(&key, &[("parts", parts.join(", "))])
        };
        let title_h = 20.0_f64.max(ui_px(14.0) * 1.4);
        let detail_h = 16.0 + (ui_px(12.0) - 12.0).max(0.0) * 1.4;
        let height = 24.0 + title_h + detail_h;
        let band = rect(
            c.left,
            c.y,
            c.width,
            if detail.is_empty() {
                24.0 + title_h
            } else {
                height
            },
        );
        if self.hovered == Some(PrHit::ChecksToggle) {
            paint.fill(cx, band, colors.sidebar_hover);
        }
        let center_y = band.pos.y + band.size.y / 2.0;
        // Original `ChecksRing`.
        let ring = rect(c.left + 12.0, center_y - 10.0, 20.0, 20.0);
        paint.arc(cx, ring, colors.surface3, 0.0, 1.0, 3.0);
        let total = checks.len() as f32;
        if total > 0.0 {
            let circumference = 2.0 * std::f32::consts::PI * 8.5;
            let mut offset = 0.0f32;
            for (presentation, matching) in &groups {
                let color = if *presentation == Check::Ignored {
                    colors.extra_muted
                } else {
                    check_color(*presentation)
                };
                let share = matching.len() as f32 / total;
                let dash = if groups.len() == 1 {
                    1.0
                } else {
                    (share - 2.0 / circumference).max(1.5 / circumference)
                };
                paint.arc(cx, ring, color, offset, offset + dash, 3.0);
                offset += share;
            }
        }
        let text_left = c.left + 12.0 + 20.0 + 8.0;
        let text_width = c.width - 12.0 - 20.0 - 8.0 - 8.0 - 14.0 - 12.0;
        if detail.is_empty() {
            paint.text_centered(
                cx,
                Font::Medium,
                ui_px(14.0),
                colors.foreground,
                text_left,
                band.pos.y,
                band.size.y,
                &headline,
                text_width,
            );
        } else {
            paint.text_fit(
                cx,
                Font::Medium,
                ui_px(14.0),
                colors.foreground,
                dvec2(text_left, band.pos.y + 12.0),
                &headline,
                text_width,
            );
            paint.text_fit(
                cx,
                Font::Regular,
                ui_px(12.0),
                colors.muted,
                dvec2(text_left, band.pos.y + 12.0 + title_h),
                &detail,
                text_width,
            );
        }
        paint.icon(
            cx,
            if self.pane.checks_open {
                "chevron-down"
            } else {
                "chevron-right"
            },
            14.0,
            colors.muted,
            dvec2(c.left + c.width - 12.0 - 7.0, center_y),
        );
        self.hits.push_clipped(band, c.view, PrHit::ChecksToggle);
        c.y += band.size.y;
        if !self.pane.checks_open || groups.is_empty() {
            return;
        }
        // Roughly eight rows; past this the list scrolls in place.
        let metrics = RowMetrics::measure(
            &mut paint.painter,
            cx,
            TextSpec::new(Font::Regular, ui_px(14.0), colors.foreground),
            None,
            0.0,
        );
        let row_h = metrics.height(32.0, 4.0, 14.0);
        let heading_h = paint.measure(cx, Font::Medium, ui_px(12.0), "Ag").y;
        let mut inner = 0.0;
        for (presentation, matching) in &groups {
            inner += 8.0 + heading_h + 4.0;
            if !self.pane.collapsed_groups.contains(presentation) {
                inner += matching.len() as f64 * row_h;
            }
        }
        inner += 8.0;
        let list_height = inner.min(268.0);
        let list = rect(c.left, c.y, c.width, list_height);
        let clip = crate::common::paint::intersect(list, c.view);
        self.checks_area = clip;
        self.checks_height = list_height;
        self.checks_content = inner;
        self.checks_scroll = self
            .checks_scroll
            .clamp(0.0, (inner - list_height).max(0.0));
        paint.begin_clip(cx, clip);
        let mut y = c.y - self.checks_scroll;
        let fallback = text(pr, "url").to_owned();
        for (presentation, matching) in &groups {
            let collapsed = self.pane.collapsed_groups.contains(presentation);
            let header = rect(c.left, y, c.width, 8.0 + heading_h + 4.0);
            let key = format!(
                "{COPY}.{}.{}",
                if matching.len() == 1 {
                    "groupOne"
                } else {
                    "groupMany"
                },
                presentation.name()
            );
            let copy = tr(&key, &[("count", matching.len().to_string())]);
            let width = paint.text_centered(
                cx,
                Font::Medium,
                ui_px(12.0),
                colors.muted,
                c.left + 12.0,
                y + 8.0,
                heading_h,
                &copy,
                c.width - 40.0,
            );
            paint.icon(
                cx,
                if collapsed {
                    "chevron-right"
                } else {
                    "chevron-down"
                },
                12.0,
                colors.muted,
                dvec2(c.left + 12.0 + width + 4.0 + 6.0, y + 8.0 + heading_h / 2.0),
            );
            self.hits
                .push_clipped(header, clip, PrHit::Group(*presentation));
            y += header.size.y;
            if collapsed {
                continue;
            }
            for check in matching {
                if y + row_h >= clip.pos.y && y <= clip.pos.y + clip.size.y {
                    let url = Some(text(check, "url"))
                        .filter(|u| !u.is_empty())
                        .unwrap_or(&fallback)
                        .to_owned();
                    self.check_row(
                        cx,
                        paint,
                        c.left,
                        y,
                        c.width,
                        row_h,
                        metrics,
                        12.0,
                        classify_check(check),
                        text(check, "name"),
                        text(check, "workflow"),
                        check_timing(check),
                        Some(url),
                        clip,
                    );
                }
                y += row_h;
            }
        }
        paint.end_clip(cx);
        c.y += list_height;
    }

    /// Original `_GitlabPipelineSection`.
    fn pipeline_section(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        c: &mut Cursor,
        facts: &Value,
    ) {
        let colors = palette();
        let metrics = RowMetrics::measure(
            &mut paint.painter,
            cx,
            TextSpec::new(Font::Regular, ui_px(14.0), colors.foreground),
            None,
            0.0,
        );
        let row_h = metrics.height(32.0, 4.0, 14.0);
        let job_h = 36.0_f64.max(row_h);
        let heading_h = paint.measure(cx, Font::Medium, ui_px(12.0), "Ag").y;
        let raw_status = text(facts, "pipelineStatus").to_owned();
        let url = text(facts, "pipelineUrl").to_owned();
        let pipeline = self.pane.pipeline.clone();
        let stages: Vec<Value> = pipeline
            .as_ref()
            .map(|p| array(p, "stages").to_vec())
            .unwrap_or_default();
        let mut counts: Vec<(Check, usize)> = Vec::new();
        for job in stages.iter().flat_map(|s| array(s, "jobs").iter()) {
            let presentation = classify_gitlab_job(text(job, "status"), flag(job, "allowFailure"));
            if presentation == Check::Ignored {
                continue;
            }
            match counts.iter_mut().find(|(c, _)| *c == presentation) {
                Some((_, n)) => *n += 1,
                None => counts.push((presentation, 1)),
            }
        }
        let summary: Vec<(usize, Option<Check>, Vec4)> = Check::COUNTED
            .iter()
            .map(|p| {
                (
                    counts
                        .iter()
                        .find(|(c, _)| c == p)
                        .map(|(_, n)| *n)
                        .unwrap_or(0),
                    Some(*p),
                    check_color(*p),
                )
            })
            .collect();
        let open = self.pane.checks_open;
        let header_top = c.y;
        self.section_header(
            cx,
            paint,
            c,
            &t("workspace.git.pr.sections.pipeline"),
            open,
            PrHit::ChecksToggle,
            &summary,
        );
        if counts.is_empty() {
            let status = classify_gitlab_job(&raw_status, false);
            check_icon(
                paint,
                cx,
                status,
                14.0,
                dvec2(c.left + c.width - 12.0 - 7.0, header_top + 16.0),
            );
        }
        if !open {
            return;
        }
        let pipeline_name = format!("Pipeline #{}", int(facts, "pipelineId"));
        let launch = Some(url.clone()).filter(|u| !u.is_empty());
        let trailing = None;
        self.check_row(
            cx,
            paint,
            c.left,
            c.y,
            c.width,
            row_h,
            metrics,
            12.0,
            classify_gitlab_job(&raw_status, false),
            &pipeline_name,
            &raw_status,
            trailing,
            launch.clone(),
            c.view,
        );
        if launch.is_some() {
            paint.icon(
                cx,
                "external-link",
                12.0,
                colors.muted,
                dvec2(c.left + c.width - 12.0 - 6.0, c.y + row_h / 2.0),
            );
        }
        c.y += row_h;
        if self.pane.pipeline_loading {
            self.empty_text(cx, paint, c, &t("workspace.git.pr.empty.loadingPipeline"));
        } else if pipeline.is_some() && stages.is_empty() {
            self.empty_text(cx, paint, c, &t("workspace.git.pr.empty.noJobs"));
        } else if pipeline.is_none() && self.pane.pipeline_error.is_some() {
            self.empty_text(
                cx,
                paint,
                c,
                &t("workspace.git.pr.empty.pipelineJobsLoadFailed"),
            );
        }
        if !self.pane.pipeline_loading {
            for stage in &stages {
                let center_y = c.y + 8.0 + heading_h / 2.0;
                check_icon(
                    paint,
                    cx,
                    classify_gitlab_job(text(stage, "status"), false),
                    14.0,
                    dvec2(c.left + 12.0 + 7.0, center_y),
                );
                paint.text_centered(
                    cx,
                    Font::Medium,
                    ui_px(12.0),
                    colors.muted,
                    c.left + 12.0 + 22.0,
                    c.y + 8.0,
                    heading_h,
                    &text(stage, "name").to_uppercase(),
                    c.width - 46.0,
                );
                c.y += 8.0 + heading_h + 4.0;
                for job in array(stage, "jobs") {
                    let allow = flag(job, "allowFailure");
                    let detail = if allow {
                        t("workspace.git.pr.empty.allowedToFail")
                    } else {
                        String::new()
                    };
                    let duration = int(job, "durationSeconds");
                    let trailing = (duration > 0).then(|| format_duration(duration));
                    let job_url = Some(text(job, "url").to_owned()).filter(|u| !u.is_empty());
                    self.check_row(
                        cx,
                        paint,
                        c.left,
                        c.y,
                        c.width,
                        job_h,
                        metrics,
                        24.0,
                        classify_gitlab_job(text(job, "status"), allow),
                        text(job, "name"),
                        &detail,
                        trailing,
                        job_url,
                        c.view,
                    );
                    c.y += job_h;
                }
            }
        }
        c.y += 12.0;
    }

    /// Original `_Avatar`: a round `avatarUrl` image (cover) over the author's
    /// identity colour; the white 10px initial only without a URL or when the
    /// image fails. Images load through the shared timeline image cache.
    fn avatar(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        activity: &Value,
        size: f64,
        center: DVec2,
    ) {
        let key = format!("avatar:{}:{size}", text(activity, "id"));
        let area = rect(center.x - size / 2.0, center.y - size / 2.0, size, size);
        let inputs =
            crate::common::layer::inputs((text(activity, "author"), text(activity, "avatarUrl")));
        self.retain(cx, paint, &key, area, inputs, |view, cx, paint| {
            view.avatar_paint(cx, paint, activity, size, center);
            size
        });
    }

    fn avatar_paint(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        activity: &Value,
        size: f64,
        center: DVec2,
    ) {
        let author = text(activity, "author");
        let fill = rgb(AVATAR_FILLS[avatar_fill_index(author)]);
        let circle = rect(center.x - size / 2.0, center.y - size / 2.0, size, size);
        paint.rounded(cx, circle, fill, size / 2.0, None);
        let url = text(activity, "avatarUrl");
        if !url.is_empty() {
            match images::image(
                cx,
                Some(&self.core),
                &self.target.server_id,
                None,
                url,
                "",
                None,
            ) {
                ImageState::Ready { texture, .. } => {
                    paint.texture(cx, circle, &texture, size / 2.0);
                    return;
                }
                ImageState::Loading => return,
                ImageState::Failed | ImageState::Error(_) => {}
            }
        }
        let initial: String = author
            .chars()
            .next()
            .map(|c| c.to_uppercase().collect())
            .unwrap_or_default();
        let px = ui_px(10.0);
        let width = paint.measure(cx, Font::Regular, px, &initial).x;
        paint.text_centered(
            cx,
            Font::Regular,
            px,
            vec4(1.0, 1.0, 1.0, 1.0),
            center.x - width / 2.0,
            center.y - size / 2.0,
            size,
            &initial,
            width + 1.0,
        );
    }

    /// Original `_ActivityHeader` in a row of `height` from `top`.
    #[allow(clippy::too_many_arguments)]
    fn activity_header(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        activity: &Value,
        avatar: f64,
        x: f64,
        top: f64,
        width: f64,
        height: f64,
        trailing_extra: Option<usize>,
        kebab: Option<(String, bool)>,
        clip: Rect,
    ) {
        self.avatar(
            cx,
            paint,
            activity,
            avatar,
            dvec2(x + avatar / 2.0, top + height / 2.0),
        );
        let key = format!("activity_header:{}:{avatar}", text(activity, "id"));
        let revealed = kebab
            .as_ref()
            .is_some_and(|(key, _)| self.hovered_region.as_ref() == Some(key));
        let hovered = kebab.as_ref().is_some_and(|(key, _)|
            matches!(&self.hovered, Some(PrHit::Kebab { key: hovered, .. }) if hovered == key));
        let inputs = crate::common::layer::inputs((
            self.activity_revision,
            trailing_extra,
            revealed,
            hovered,
        ));
        self.retain(
            cx,
            paint,
            &key,
            rect(x, top, width, height),
            inputs,
            |view, cx, paint| {
                view.activity_header_paint(
                    cx,
                    paint,
                    activity,
                    avatar,
                    x,
                    top,
                    width,
                    height,
                    trailing_extra,
                    kebab,
                    clip,
                );
                height
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn activity_header_paint(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        activity: &Value,
        avatar: f64,
        x: f64,
        top: f64,
        width: f64,
        height: f64,
        trailing_extra: Option<usize>,
        kebab: Option<(String, bool)>,
        clip: Rect,
    ) {
        let colors = palette();
        let center_y = top + height / 2.0;
        let mut cursor = x + avatar + 8.0;
        let right_edge = x + width;
        // Trailing: kebab, count, age (right to left).
        let mut right = right_edge;
        if let Some((key, thread)) = kebab {
            let visible = self.hovered_region.as_deref() == Some(key.as_str())
                || crate::common::is_compact_layout(cx)
                || host::is_mobile_platform();
            let slot = rect(right - 22.0, center_y - 9.0, 22.0, 18.0);
            if visible {
                let hit = PrHit::Kebab {
                    key: key.clone(),
                    body: text(activity, "body").to_owned(),
                    url: text(activity, "url").to_owned(),
                    thread,
                };
                let hovered = self.hovered.as_ref() == Some(&hit);
                if hovered {
                    paint.rounded(cx, slot, colors.surface2, 4.0, None);
                }
                paint.icon(
                    cx,
                    "ellipsis",
                    14.0,
                    if hovered {
                        colors.foreground
                    } else {
                        colors.muted
                    },
                    slot.center(),
                );
                self.hits.push_clipped(slot, clip, hit);
            }
            right -= 22.0 + 8.0;
        }
        if let Some(count) = trailing_extra {
            let label = count.to_string();
            let w = paint.measure(cx, Font::Regular, ui_px(12.0), &label).x;
            paint.text_centered(
                cx,
                Font::Regular,
                ui_px(12.0),
                colors.muted,
                right - w,
                top,
                height,
                &label,
                w + 1.0,
            );
            paint.icon(
                cx,
                "message-square",
                11.0,
                colors.muted,
                dvec2(right - w - 3.0 - 6.0, center_y),
            );
            right -= w + 3.0 + 12.0 + 8.0;
        }
        let age = format_age(int(activity, "createdAt"), now_ms());
        let age_width = paint.measure(cx, Font::Regular, ui_px(12.0), &age).x;
        paint.text_centered(
            cx,
            Font::Regular,
            ui_px(12.0),
            colors.muted,
            right - age_width,
            top,
            height,
            &age,
            age_width + 1.0,
        );
        right -= age_width + 8.0;
        let review = text(activity, "kind") == "review";
        let review_state = text(activity, "reviewState");
        let verb_key = if !review {
            "commented"
        } else {
            match review_state {
                "approved" => "approved",
                "changes_requested" => "requestedChanges",
                _ => "reviewed",
            }
        };
        let verb = t(&format!("workspace.git.pr.activity.{verb_key}")).to_lowercase();
        let (verb_icon, verb_color) = match (review, review_state) {
            (true, "approved") => (Some("circle-check"), colors.success),
            (true, "changes_requested") => (Some("circle-x"), colors.danger),
            _ => (None, colors.muted),
        };
        let verb_width = paint.measure(cx, Font::Regular, ui_px(12.0), &verb).x
            + if verb_icon.is_some() { 16.0 } else { 0.0 };
        let author_width = (right - cursor - 8.0 - verb_width).max(0.0);
        cursor += paint.text_centered(
            cx,
            Font::Regular,
            ui_px(14.0),
            colors.foreground,
            cursor,
            top,
            height,
            text(activity, "author"),
            author_width,
        ) + 8.0;
        if let Some(icon) = verb_icon {
            paint.icon(cx, icon, 12.0, verb_color, dvec2(cursor + 6.0, center_y));
            cursor += 16.0;
        }
        paint.text_centered(
            cx,
            Font::Regular,
            ui_px(12.0),
            verb_color,
            cursor,
            top,
            height,
            &verb,
            (right - cursor).max(0.0),
        );
    }

    /// Original `_markdownBody`: `PsessMarkdown(data: body, compact: true,
    /// onTapLink: _launch)` at `pos`, through the timeline's native Markdown
    /// painter (palette colours, selection, link taps, code copy). Returns its
    /// height; offscreen bodies reuse their last height without drawing.
    #[allow(clippy::too_many_arguments)]
    fn markdown_body(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        kit: &mut ChatKit,
        key: &str,
        body: &str,
        pos: DVec2,
        width: f64,
        clip: Rect,
    ) -> f64 {
        let part = format!("body:{key}");
        let height = self.heights.get(key).copied().unwrap_or(40.0);
        let inputs = crate::common::layer::inputs((
            self.timeline_entries_key,
            self.look.map(|look| look.syntax.as_str()),
        ));
        self.retain(
            cx,
            paint,
            &part,
            rect(pos.x, pos.y, width, height),
            inputs,
            |view, cx, _| view.markdown_body_paint(cx, kit, key, body, pos, width, clip),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn markdown_body_paint(
        &mut self,
        cx: &mut Cx2d,
        kit: &mut ChatKit,
        key: &str,
        body: &str,
        pos: DVec2,
        width: f64,
        clip: Rect,
    ) -> f64 {
        let replaced = self
            .bodies
            .entry(key.to_owned())
            .or_default()
            .replace_source(self.timeline_entries_key, body);
        if replaced
            && (self.selection.as_ref().is_some_and(|s| s.key == key)
                || self
                    .body_pressed
                    .as_ref()
                    .is_some_and(|press| press.key == key)
                || self
                    .body_bar_drag
                    .as_ref()
                    .is_some_and(|(name, _)| name == key))
        {
            self.cancel_gesture(cx);
        }
        let cached = self.heights.get(key).copied();
        let estimate = cached.unwrap_or(40.0);
        let visible = pos.y + estimate >= clip.pos.y && pos.y <= clip.pos.y + clip.size.y;
        if !visible && cached.is_some() {
            return estimate;
        }
        let Some(look) = self.look else {
            return estimate;
        };
        let width = width.max(1.0);
        let entry = self.bodies.get_mut(key).unwrap();
        entry.canvas.begin(pos);
        entry.canvas.viewport = Some(clip);
        kit.begin_layer(cx);
        let mut opts = MdOpts {
            font_size: look.ui(14.0),
            key,
            find: None,
            core: Some(&self.core),
            host_id: &self.target.server_id,
            workspace_root: None,
            syntax_theme: look.syntax.as_str(),
            counter: 0,
        };
        let mut d = Draw {
            kit,
            canvas: &mut entry.canvas,
            look,
            state: &mut entry.state,
            now: now_seconds(),
            area: Area::Empty,
            owner: None,
            animating: false,
            indicators: None,
        };
        // Static PR Markdown is laid out synchronously. Async assets and
        // highlighting invalidate this retained list when their results arrive.
        let height = md::draw(
            cx, &mut d, &mut opts, body, pos.x, pos.y, width, false, false,
        );
        if let Some(selection) = self.selection.as_mut().filter(|s| s.key == key) {
            if let Some((point, endpoint)) = selection.rehit.take() {
                selection.extend(&mut entry.canvas, point, endpoint);
            }
            // Keep the painted area, not a provisional rectangle: the panel
            // and its retained body can be aligned or clipped independently.
            let rects = entry.canvas.selection_rects();
            selection.highlight = if rects.is_empty() {
                Area::Empty
            } else {
                let color = with_alpha(look.palette.primary, 0.4);
                kit.rect.begin_many_instances(cx);
                for r in rects {
                    kit.rect(cx, r, color, 0.0);
                }
                kit.rect.end_many_instances(cx);
                kit.rect.area()
            };
        }
        self.body_rects
            .push((key.to_owned(), rect(pos.x, pos.y, width, height)));
        self.heights.insert(key.to_owned(), height);
        height
    }

    fn card_border(cx: &mut Cx2d, paint: &mut GitPaint, area: Rect, radius: f64, fill: Vec4) {
        paint.rounded(cx, area, fill, radius, Some((palette().border, 1.0)));
    }

    /// Original `_TimelineEntryCard`.
    fn entry(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        c: &mut Cursor,
        entry: &Entry,
        number: Option<i64>,
        kit: &mut ChatKit,
    ) {
        let colors = palette();
        let collapsed = self.pane.entry_collapsed(number, entry);
        let id = entry.id();
        let x = c.left + 12.0;
        let width = c.width - 24.0;
        let header_h = 36.0_f64.max(ui_px(14.0) * 1.4 + 12.0);
        match entry {
            Entry::Single(activity) => {
                let has_body = !text(activity, "body").trim().is_empty();
                if !has_body {
                    // Original `eventRow`: an unbordered header row, 8px below.
                    let band = rect(x, c.y, width, header_h);
                    let hit = PrHit::Launch(text(activity, "url").to_owned());
                    if self.hovered.as_ref() == Some(&hit) {
                        paint.fill(cx, band, colors.sidebar_hover);
                    }
                    self.hits.push_clipped(band, c.view, hit);
                    self.regions.push((band, id.clone()));
                    self.activity_header(
                        cx,
                        paint,
                        activity,
                        20.0,
                        x + 12.0,
                        c.y,
                        width - 24.0,
                        header_h,
                        None,
                        Some((id, false)),
                        c.view,
                    );
                    c.y += header_h + 8.0;
                    return;
                }
                let top = c.y;
                let body_height = if collapsed {
                    0.0
                } else {
                    self.heights
                        .get(&format!("{id}:body"))
                        .copied()
                        .unwrap_or(40.0)
                        + 8.0
                        + 12.0
                };
                let card = rect(x, top, width, header_h + body_height);
                Self::card_border(cx, paint, card, 8.0, colors.sidebar);
                let header = rect(x, top, width, header_h);
                let hit = PrHit::Entry {
                    id: id.clone(),
                    default_collapsed: entry.collapsed_by_default(),
                };
                if self.hovered.as_ref() == Some(&hit) {
                    paint.rounded(cx, header, colors.sidebar_hover, 8.0, None);
                }
                self.hits.push_clipped(header, c.view, hit);
                self.regions.push((card, id.clone()));
                self.activity_header(
                    cx,
                    paint,
                    activity,
                    20.0,
                    x + 12.0,
                    top,
                    width - 24.0,
                    header_h,
                    None,
                    Some((id.clone(), false)),
                    c.view,
                );
                let mut y = top + header_h;
                if !collapsed {
                    let height = self.markdown_body(
                        cx,
                        paint,
                        kit,
                        &format!("{id}:body"),
                        text(activity, "body"),
                        dvec2(x + 12.0, y + 8.0),
                        width - 24.0,
                        c.view,
                    );
                    y += 8.0 + height + 12.0;
                }
                c.y = y + 12.0;
            }
            Entry::Thread(thread) => {
                let top = c.y;
                let start = self.markdown_estimate(thread, collapsed);
                let card = rect(x, top, width, start);
                Self::card_border(cx, paint, card, 8.0, colors.sidebar);
                let end = self.thread_block(cx, paint, thread, x, top, width, number, c.view, kit);
                c.y = end + 12.0;
            }
            Entry::Review { review, threads } => {
                let top = c.y;
                let estimate = self
                    .heights
                    .get(&format!("{id}:card"))
                    .copied()
                    .unwrap_or(36.0);
                let card = rect(x, top, width, estimate);
                Self::card_border(cx, paint, card, 8.0, colors.sidebar);
                let header = rect(x, top, width, header_h);
                let hit = PrHit::Entry {
                    id: id.clone(),
                    default_collapsed: false,
                };
                if self.hovered.as_ref() == Some(&hit) {
                    paint.rounded(cx, header, colors.sidebar_hover, 8.0, None);
                }
                self.hits.push_clipped(header, c.view, hit);
                self.regions.push((card, id.clone()));
                let count = collapsed.then_some(threads.len());
                self.activity_header(
                    cx,
                    paint,
                    review,
                    20.0,
                    x + 12.0,
                    top,
                    width - 24.0,
                    header_h,
                    count,
                    Some((id.clone(), false)),
                    c.view,
                );
                let mut y = top + header_h;
                if !collapsed {
                    if !text(review, "body").trim().is_empty() {
                        let height = self.markdown_body(
                            cx,
                            paint,
                            kit,
                            &format!("{id}:body"),
                            text(review, "body"),
                            dvec2(x + 12.0, y + 8.0),
                            width - 24.0,
                            c.view,
                        );
                        y += 8.0 + height + 12.0;
                    }
                    if !threads.is_empty() {
                        y += 4.0;
                        for thread in threads {
                            let inner_x = x + 12.0;
                            let inner_width = width - 24.0;
                            let thread_top = y;
                            let estimate = self.markdown_estimate(
                                thread,
                                self.pane.is_collapsed(
                                    number,
                                    &thread_id(thread),
                                    thread_collapsed_by_default(thread),
                                ),
                            );
                            Self::card_border(
                                cx,
                                paint,
                                rect(inner_x, thread_top, inner_width, estimate),
                                6.0,
                                colors.sidebar,
                            );
                            y = self.thread_block(
                                cx,
                                paint,
                                thread,
                                inner_x,
                                thread_top,
                                inner_width,
                                number,
                                c.view,
                                kit,
                            ) + 8.0;
                        }
                        y += 4.0;
                    }
                }
                self.heights.insert(format!("{id}:card"), y - top);
                c.y = y + 12.0;
            }
        }
    }

    /// The last drawn height of a thread block (for its border before drawing).
    fn markdown_estimate(&self, thread: &Thread, collapsed: bool) -> f64 {
        let key = format!("{}:block:{collapsed}", thread_id(thread));
        self.heights.get(&key).copied().unwrap_or(36.0)
    }

    /// Original `_ThreadBlock`; returns its bottom.
    #[allow(clippy::too_many_arguments)]
    fn thread_block(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        thread: &Thread,
        x: f64,
        top: f64,
        width: f64,
        number: Option<i64>,
        clip: Rect,
        kit: &mut ChatKit,
    ) -> f64 {
        let colors = palette();
        let id = thread_id(thread);
        let collapsed = self
            .pane
            .is_collapsed(number, &id, thread_collapsed_by_default(thread));
        let header_h = 36.0_f64.max(ui_px(12.0) * 1.4 + 12.0);
        let header = rect(x + 1.0, top + 1.0, width - 2.0, header_h);
        let hit = PrHit::Entry {
            id: id.clone(),
            default_collapsed: thread_collapsed_by_default(thread),
        };
        let hovered = self.hovered.as_ref() == Some(&hit);
        paint.fill(
            cx,
            header,
            if hovered {
                colors.sidebar_hover
            } else {
                colors.surface1
            },
        );
        self.hits.push_clipped(header, clip, hit);
        let center_y = header.pos.y + header_h / 2.0;
        let mut right = header.pos.x + header.size.x - 12.0;
        let root = &thread.comments[0];
        let kebab_visible = self.hovered_region.as_deref() == Some(id.as_str())
            || crate::common::is_compact_layout(cx)
            || host::is_mobile_platform();
        let slot = rect(right - 22.0, center_y - 9.0, 22.0, 18.0);
        if kebab_visible {
            let kebab = PrHit::Kebab {
                key: id.clone(),
                body: String::new(),
                url: text(root, "url").to_owned(),
                thread: true,
            };
            if self.hovered.as_ref() == Some(&kebab) {
                paint.rounded(cx, slot, colors.surface2, 4.0, None);
            }
            paint.icon(cx, "ellipsis", 14.0, colors.muted, slot.center());
            self.hits.push_clipped(slot, clip, kebab);
        }
        right -= 22.0 + 8.0;
        if collapsed {
            let label = thread.comments.len().to_string();
            let w = paint.measure(cx, Font::Regular, ui_px(12.0), &label).x;
            paint.text_centered(
                cx,
                Font::Regular,
                ui_px(12.0),
                colors.muted,
                right - w,
                header.pos.y,
                header_h,
                &label,
                w + 1.0,
            );
            paint.icon(
                cx,
                "message-square",
                11.0,
                colors.muted,
                dvec2(right - w - 9.0, center_y),
            );
            right -= w + 3.0 + 12.0 + 8.0;
        }
        let mut cursor = header.pos.x + 12.0;
        let path_label = if text(&thread.location, "path").is_empty() {
            t("workspace.git.pr.thread.discussion")
        } else {
            thread_path(&thread.location)
        };
        let mut badges: Vec<(String, Vec4)> = Vec::new();
        if thread.is_resolved == Some(true) {
            badges.push((t("workspace.git.pr.thread.resolved"), colors.success));
        }
        if flag(&thread.location, "isOutdated") {
            badges.push((t("workspace.git.pr.thread.outdated"), colors.muted));
        }
        let badge_width: f64 = badges
            .iter()
            .map(|(l, _)| paint.measure(cx, Font::Regular, ui_px(11.0), l).x + 12.0 + 8.0)
            .sum();
        cursor += paint.text_centered(
            cx,
            Font::Mono,
            ui_px(12.0),
            colors.foreground,
            cursor,
            header.pos.y,
            header_h,
            &path_label,
            (right - cursor - badge_width).max(0.0),
        ) + 8.0;
        for (label, color) in badges {
            let w = paint.measure(cx, Font::Regular, ui_px(11.0), &label).x + 12.0;
            let pill_h = 18.0 + (ui_px(11.0) - 11.0).max(0.0) * 1.4;
            let pill = rect(cursor, center_y - pill_h / 2.0, w, pill_h);
            paint.rounded(cx, pill, with_alpha(color, 0.15), 9.0, None);
            paint.text_centered(
                cx,
                Font::Regular,
                ui_px(11.0),
                color,
                cursor + 6.0,
                pill.pos.y,
                pill.size.y,
                &label,
                w,
            );
            cursor += w + 8.0;
        }
        self.regions.push((
            rect(x, top, width, self.markdown_estimate(thread, collapsed)),
            id.clone(),
        ));
        let mut y = top + header_h + 1.0;
        if !collapsed {
            y = self.thread_comment(cx, paint, root, x, y, width, true, clip, kit);
            let replies = &thread.comments[1..];
            if !replies.is_empty() {
                y += 8.0;
                for reply in replies {
                    let key = format!("{}:reply", text(reply, "id"));
                    let estimate = self.heights.get(&key).copied().unwrap_or(40.0);
                    let box_area = rect(x + 12.0, y, width - 24.0, estimate);
                    paint.rounded(
                        cx,
                        box_area,
                        colors.surface1,
                        6.0,
                        Some((colors.border, 1.0)),
                    );
                    let end = self.thread_comment(
                        cx,
                        paint,
                        reply,
                        x + 12.0,
                        y,
                        width - 24.0,
                        false,
                        clip,
                        kit,
                    );
                    self.heights.insert(key, end - y);
                    y = end + 8.0;
                }
            }
        }
        self.heights
            .insert(format!("{id}:block:{collapsed}"), y - top);
        y
    }

    /// Original `_ThreadComment`; returns its bottom.
    #[allow(clippy::too_many_arguments)]
    fn thread_comment(
        &mut self,
        cx: &mut Cx2d,
        paint: &mut GitPaint,
        comment: &Value,
        x: f64,
        top: f64,
        width: f64,
        top_border: bool,
        clip: Rect,
        kit: &mut ChatKit,
    ) -> f64 {
        let colors = palette();
        if top_border {
            paint.fill(cx, rect(x, top, width, 1.0), colors.border);
        }
        let id = text(comment, "id").to_owned();
        let region = rect(
            x,
            top,
            width,
            self.heights
                .get(&format!("{id}:comment"))
                .copied()
                .unwrap_or(40.0),
        );
        self.regions.push((region, id.clone()));
        let header_h = 24.0_f64.max(ui_px(14.0) * 1.4);
        self.activity_header(
            cx,
            paint,
            comment,
            16.0,
            x + 12.0,
            top + 8.0,
            width - 24.0,
            header_h,
            None,
            Some((id.clone(), false)),
            clip,
        );
        let mut y = top + 8.0 + header_h + 4.0;
        if !text(comment, "body").trim().is_empty() {
            y += 8.0;
            y += self.markdown_body(
                cx,
                paint,
                kit,
                &format!("{id}:body"),
                text(comment, "body"),
                dvec2(x + 12.0, y),
                width - 24.0,
                clip,
            );
        }
        y += 8.0;
        self.heights.insert(format!("{id}:comment"), y - top);
        y
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::makepad_draw::text::layouter::LaidoutText;
    use std::rc::Rc;

    fn comment() -> Canvas {
        let mut canvas = Canvas::default();
        for paragraph in ["first line", "한글 middle", "last line"] {
            let layout = LaidoutText::from_rows(paragraph.into(), Vec::new());
            canvas.add_run(Rc::new(layout), DVec2::default(), Some('\n'));
        }
        canvas
    }

    #[test]
    fn triple_click_drag_reverses_by_comment_paragraph_not_whole_body() {
        let mut canvas = comment();
        let mut selection = BodySelection::default();
        selection.begin(
            &mut canvas,
            DVec2::default(),
            "first line\n한".len(),
            TextSelectionUnit::from_taps(3),
            false,
        );
        assert_eq!(canvas.selected_text().as_deref(), Some("한글 middle\n"));
        selection.extend_to(&mut canvas, 2, None);
        assert_eq!(
            canvas.selected_text().as_deref(),
            Some("first line\n한글 middle\n")
        );
        let last = canvas.source_len() - 1;
        selection.extend_to(&mut canvas, last, None);
        assert_eq!(
            canvas.selected_text().as_deref(),
            Some("한글 middle\nlast line")
        );
    }

    #[test]
    fn shift_after_reversed_word_drag_keeps_the_original_far_anchor() {
        let mut canvas = comment();
        let mut selection = BodySelection::default();
        selection.begin(
            &mut canvas,
            DVec2::default(),
            "first line\n한".len(),
            TextSelectionUnit::Word,
            false,
        );
        selection.extend_to(&mut canvas, 8, None);
        assert_eq!(canvas.selected_text().as_deref(), Some("line\n한글"));
        selection.begin(
            &mut canvas,
            DVec2::default(),
            0,
            TextSelectionUnit::Character,
            true,
        );
        assert_eq!(canvas.selected_text().as_deref(), Some("first line\n한글"));
        let last = canvas.source_len();
        selection.extend_to(&mut canvas, last, None);
        assert_eq!(
            canvas.selected_text().as_deref(),
            Some(" middle\nlast line")
        );
    }

    #[test]
    fn release_leaves_the_held_word_available_for_copy_and_handle_adjustment() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut canvas = comment();
        let mut selection = BodySelection {
            uid: Some(12),
            ..Default::default()
        };
        selection.begin(
            &mut canvas,
            DVec2::default(),
            "first line\n".len(),
            TextSelectionUnit::Word,
            false,
        );
        selection.release(&mut cx, &canvas);
        assert!(selection.show_actions);
        assert_eq!(canvas.selected_text().as_deref(), Some("한글"));
        selection.extend_to(&mut canvas, 6, Some(TextHandleEndpoint::Anchor));
        assert_eq!(canvas.selected_text().as_deref(), Some("line\n한글"));
        let actions = BodySelection::capabilities(&canvas);
        assert!(actions.copy && actions.select_all && !actions.cut && !actions.paste);
    }

    #[test]
    fn leaving_a_link_cancels_activation_even_after_return_but_preserves_drag_start() {
        let link = HitTarget::OpenFile("src/main.rs".into());
        let mut press = BodyPress {
            key: "review:body".into(),
            uid: None,
            target: Some(link.clone()),
            link_offset: Some(7),
        };
        assert!(press.track(true, Some(&link), 1.0));
        assert_eq!(press.target.as_ref(), Some(&link));
        assert!(press.track(true, None, 1.0));
        assert!(press.track(true, Some(&link), 0.0));
        assert!(press.target.is_none());
        assert_eq!(press.link_offset, Some(7));
        press.target = Some(link.clone());
        assert!(press.track(true, Some(&link), TAP_COUNT_DISTANCE));
        assert!(press.target.is_none());
    }

    #[test]
    fn comment_refresh_distinguishes_edits_and_pr_changes_from_repeated_fetches() {
        let mut body = MdBody::default();
        body.replace_source(Some((12, 1)), "keep");
        assert!(!body.replace_source(Some((12, 2)), "keep"));
        assert!(body.replace_source(Some((12, 3)), "keep edited"));
        assert!(body.replace_source(Some((13, 4)), "keep edited"));
    }

    #[test]
    fn code_selection_scroll_stops_at_the_inner_bound_and_can_reverse() {
        let mut body = MdBody::default();
        body.canvas.add_hit(
            rect(0.0, 0.0, 80.0, 30.0),
            HitTarget::ScrollX("code".into()),
        );
        body.state.extent_x.insert("code".into(), 10.0);
        let point = dvec2(79.0, 12.0);
        assert!(body.scroll(point, dvec2(15.0, 0.0)));
        assert_eq!(body.state.scroll_x["code"], 10.0);
        assert!(!body.scroll(point, dvec2(4.0, 0.0)));
        assert!(body.scroll(point, dvec2(-5.0, 0.0)));
        assert_eq!(body.state.scroll_x["code"], 5.0);
    }
}
