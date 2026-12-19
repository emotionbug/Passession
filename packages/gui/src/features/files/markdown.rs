//! A file is a static timeline Markdown document with an optional literal YAML
//! header. The file panel owns scrolling, focus and host-relative navigation;
//! parsing, projection, image acquisition, hit regions and rich copy are shared.

use std::rc::Rc;
use std::time::Instant;

use makepad_widgets::makepad_draw::event::TAP_COUNT_DISTANCE;
use makepad_widgets::text_input::TextEditShortcut;
use makepad_widgets::*;
use pulldown_cmark::Alignment;
use serde_json::Value;

use crate::features::timeline::canvas::{Canvas, ChatKit, HitTarget};
use crate::features::timeline::chat_row::hover_key;
use crate::features::timeline::links::{FileLinkSourceType, parse_inline_path_token};
use crate::features::timeline::markdown::{
    MdOpts,
    model::{Block, Inline, TableCell},
    view,
    worker::ParseOptions,
};
use crate::features::timeline::paint::{Draw, Look, MOBILE, RowState, now_seconds};
use crate::features::timeline::scrollbar::BarDrag;
use crate::theme::{self, with_alpha};

use super::file_view::FileTarget;
use super::kit::rect;
use super::path::{remote_absolute, remote_parent};

/// Splits `^\uFEFF?---[ \t]*\r?\n(…)\r?\n---[ \t]*(\r?\n|$)` front matter into display rows
/// and the remaining body. Invalid or non-mapping metadata stays visible as source.
pub fn front_matter(text: &str) -> (Vec<(String, String)>, &str) {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = body.strip_prefix("---") else {
        return (Vec::new(), text);
    };
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = match rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
    {
        Some(rest) => rest,
        None => return (Vec::new(), text),
    };
    // The first `---` line after at least one metadata line closes the block (the regex's lazy
    // group must be followed by a line break and the marker).
    let mut offset = 0;
    let mut closing = None;
    for line in rest.split_inclusive('\n') {
        let stripped = line
            .trim_end_matches(['\n', '\r'])
            .trim_end_matches([' ', '\t']);
        if stripped == "---" && offset > 0 {
            closing = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let Some((yaml_end, body_start)) = closing else {
        return (Vec::new(), text);
    };
    let yaml = rest[..yaml_end].trim_end_matches(['\n', '\r']);
    let Ok(metadata) = serde_yaml::from_str::<serde_yaml::Value>(yaml) else {
        return (Vec::new(), text);
    };
    let serde_yaml::Value::Mapping(map) = metadata else {
        return (Vec::new(), text);
    };
    let rows = map
        .iter()
        .map(|(key, value)| {
            (
                yaml_scalar(key).unwrap_or_else(|| format_yaml(key)),
                format_yaml(value),
            )
        })
        .collect();
    let consumed = text.len() - rest.len() + body_start;
    (rows, &text[consumed.min(text.len())..])
}

fn yaml_scalar(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::Null => Some("null".to_owned()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Tagged(tagged) => yaml_scalar(&tagged.value),
        _ => None,
    }
}

fn format_yaml(value: &serde_yaml::Value) -> String {
    if let Some(scalar) = yaml_scalar(value) {
        return scalar;
    }
    if let serde_yaml::Value::Sequence(items) = value
        && let Some(parts) = items.iter().map(yaml_scalar).collect::<Option<Vec<_>>>()
    {
        return parts.join(", ");
    }
    let json: Value = serde_yaml::from_value(value.clone()).unwrap_or(Value::Null);
    serde_json::to_string_pretty(&json).unwrap_or_default()
}

/// Building cells from plain text keeps markup in metadata (including pipes,
/// embedded line breaks and links) literal and out of the Markdown parser.
fn metadata(rows: Vec<(String, String)>) -> Option<Block> {
    if rows.is_empty() {
        return None;
    }
    let cell = |column, text| {
        TableCell::new(
            column,
            column == 0,
            Alignment::Left,
            vec![Inline::Text {
                text,
                style: Default::default(),
            }],
        )
    };
    Some(Block::Table {
        caption: Vec::new(),
        columns: 2,
        head_rows: 0,
        rows: rows
            .into_iter()
            .map(|(key, value)| vec![cell(0, key), cell(1, value)])
            .collect(),
    })
}

#[derive(Default)]
pub(super) struct MarkdownPreview {
    revision: Option<(u64, u64)>,
    key: String,
    directory: String,
    source: Option<Rc<Value>>,
    header: Option<Block>,
    state: RowState,
    canvas: Canvas,
    prepare_frame: NextFrame,
    height: f64,
    scroll_y: f64,
    area: Rect,
    owner: Area,
    owner_draw_pos: DVec2,
    pressed: Option<HitTarget>,
    drag: TextSelectionController,
    thumb_drag: Option<(f64, f64)>,
    inner_drag: Option<BarDrag>,
    touch_scroll: makepad_widgets::scroll_bars::TouchScroll,
    touch_x: Option<f64>,
    selection_handles: Option<TextSelectionHandles>,
    handle_endpoint: Option<TextHandleEndpoint>,
    selection_rehit: Option<DVec2>,
    owns_selection: bool,
    touch_selection: bool,
    show_actions: bool,
}

impl MarkdownPreview {
    /// Called only when preview is visible. Edits made in Source mode cost no
    /// Markdown work, and a repaint never replaces the active gesture.
    pub(super) fn prepare(
        &mut self,
        cx: &mut Cx,
        revision: (u64, u64),
        text: &str,
        target: &FileTarget,
    ) {
        if self.revision == Some(revision) {
            return;
        }
        self.clear_selection(cx);
        let (front, body) = front_matter(text);
        self.revision = Some(revision);
        self.key = format!("file:{}:{}", revision.0, revision.1);
        self.directory = remote_parent(&remote_absolute(&target.cwd, &target.path));
        self.source = Some(Rc::new(Value::String(body.to_owned())));
        self.header = metadata(front);
        self.state = RowState::default();
        self.state.preview_images = Some(Box::default());
        self.canvas = Canvas::default();
        self.touch_scroll = crate::common::widgets::touch_scroll();
    }

    pub(super) fn ready(&self) -> bool {
        self.state.markdown_worker.published().is_some()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw(
        &mut self,
        cx: &mut Cx2d,
        kit: &mut ChatKit,
        area: Rect,
        owner: Area,
        core: Option<&psess_gui_core::CoreHandle>,
        host_id: &str,
        syntax: psess_highlight::SyntaxThemeId,
    ) {
        self.owner = owner;
        self.owner_draw_pos = owner.rect(cx).pos;
        self.area = area;
        let compact = area.size.x < 768.0;
        let look = Look {
            palette: theme::current_palette(),
            typo: theme::current_typography(),
            compact,
            mobile: MOBILE,
            list_inset: if compact { 12.0 } else { 16.0 },
            syntax,
        };
        let now = now_seconds();
        if let Some(source) = &self.source {
            let worker = &mut self.state.markdown_worker;
            worker.update(
                (&self.key, host_id, ""),
                source.clone(),
                false,
                ParseOptions {
                    root: Some(&self.directory),
                    linkify: true,
                    find: None,
                },
                now,
                |bytes| view::admit_history_inline(cx, bytes),
            );
            worker.prepend_to_first(&mut self.header);
            if worker.candidate().is_some() {
                self.source = None;
            }
        }
        let mut opts = MdOpts {
            font_size: look.content(),
            key: &self.key,
            find: None,
            core,
            host_id,
            workspace_root: Some(&self.directory),
            syntax_theme: syntax.as_str(),
            counter: 0,
        };
        let frame = (area.size.x - look.list_inset * 2.0).clamp(0.0, look.typo.content_max_width);
        let width = (frame - 16.0).max(1.0);
        let pos = area.pos + dvec2((area.size.x - width) * 0.5, 16.0 - self.scroll_y);
        let selection_source = self.canvas.selection_source_hash();
        self.canvas.begin(pos);
        self.canvas.viewport = Some(area);
        cx.begin_turtle(Walk::abs_rect(area), Layout::default());
        kit.begin_layer(cx);
        kit.viewport = Some(area);
        let mut draw = Draw {
            kit,
            canvas: &mut self.canvas,
            look,
            state: &mut self.state,
            now,
            area: owner,
            owner: None,
            animating: false,
            indicators: None,
        };
        let height = view::draw_worker(cx, &mut draw, &mut opts, pos.x, pos.y, width);
        let mut again = draw.animating;
        if selection_source != self.canvas.selection_source_hash()
            || (self.drag.is_active() && self.canvas.runs.is_empty())
        {
            self.clear_selection(cx);
        } else if let Some(point) = self.selection_rehit.take() {
            self.extend_selection(point);
        }
        if self.ready() {
            self.height = height + 32.0;
            let max = (self.height - area.size.y).max(0.0);
            if self.scroll_y > max {
                self.scroll_y = max;
                again = true;
            }
            if max > 1.0 {
                let h = (area.size.y * area.size.y / self.height)
                    .max(24.0)
                    .min(area.size.y);
                let y = area.pos.y + (area.size.y - h) * self.scroll_y / max;
                kit.rect(
                    cx,
                    rect(area.pos.x + area.size.x - 6.0, y, 4.0, h),
                    with_alpha(look.palette.muted, 0.35),
                    2.0,
                );
            }
        }
        if again {
            self.prepare_frame = cx.new_next_frame();
        }
        let mut action_anchor = None;
        for r in self.canvas.selection_rects() {
            kit.rect(cx, r, with_alpha(look.palette.accent, 0.35), 0.0);
            action_anchor.get_or_insert(r);
        }
        kit.viewport = None;
        cx.end_turtle();
        if self.touch_selection
            && let Some((anchor, cursor)) = self.canvas.selection
        {
            let a = self
                .canvas
                .caret_rect(anchor, anchor <= cursor)
                .unwrap_or_default();
            let b = self
                .canvas
                .caret_rect(cursor, cursor < anchor)
                .unwrap_or_default();
            self.selection_handles
                .get_or_insert_with(|| TextSelectionHandles::new(cx))
                .draw(
                    cx,
                    owner,
                    self.canvas.selection_viewport(area, self.handle_endpoint),
                    a,
                    b,
                    anchor == cursor,
                    false,
                );
        }
        if TextInteraction::is_mobile()
            && !self
                .selection_handles
                .as_ref()
                .is_some_and(TextSelectionHandles::is_dragging)
            && (self.show_actions || (self.owns_selection && cx.text_actions_active(self.owner)))
        {
            self.show_actions = false;
            if let Some(anchor) = action_anchor {
                cx.show_text_actions(self.owner, anchor, self.text_actions());
            } else {
                cx.clear_text_selection(self.owner);
                cx.claim_text_selection(self.owner);
            }
        }
    }

    fn finish_drag(&mut self, cx: &mut Cx) {
        self.drag.finish(cx);
        self.handle_endpoint = None;
        self.selection_rehit = None;
        self.thumb_drag = None;
        self.inner_drag = None;
        self.state.dragging_bar = None;
        self.pressed = None;
        self.touch_x = None;
        self.touch_scroll.reset();
    }

    pub(super) fn clear_selection(&mut self, cx: &mut Cx) {
        if let Some(handles) = &mut self.selection_handles {
            handles.cancel(cx);
        }
        if self.owns_selection {
            cx.clear_text_selection(self.owner);
        }
        self.owns_selection = false;
        self.touch_selection = false;
        self.show_actions = false;
        self.canvas.selection = None;
        self.finish_drag(cx);
    }

    fn text_actions(&self) -> TextActionCapabilities {
        TextActionCapabilities {
            copy: self.canvas.selected_range().is_some(),
            select_all: self.canvas.source_len() > 0,
            ..Default::default()
        }
    }

    // FileView unshifts hits into drawn coordinates. Pointer tracking and the magnifier
    // need window coordinates, including any parent alignment applied after drawing.
    fn selection_viewport(&self, cx: &Cx) -> (DVec2, Rect) {
        let viewport = self
            .canvas
            .selection_viewport(self.area, self.handle_endpoint);
        cx.text_selection_viewport(self.owner, self.owner_draw_pos, viewport)
    }

    fn begin_selection(
        &mut self,
        cx: &mut Cx,
        abs: DVec2,
        touch: bool,
        unit: TextSelectionUnit,
        shift: bool,
    ) {
        let Some(offset) = self.canvas.offset_at(abs - self.canvas.origin) else {
            return;
        };
        let mut range = self.canvas.selection_span(unit, offset);
        if shift
            && unit == TextSelectionUnit::Character
            && let Some((anchor, _)) = self.canvas.selection
        {
            range.0 = anchor;
        }
        let (translation, _) = self.selection_viewport(cx);
        self.drag.begin(abs + translation, touch, unit, range);
        self.canvas.selection = Some(range);
        self.touch_selection = TextInteraction::is_mobile() && touch;
        self.show_actions = self.touch_selection && range.0 != range.1;
        cx.claim_text_selection(self.owner);
        self.owns_selection = true;
        if touch && !TextInteraction::is_mobile() {
            cx.show_text_context_menu(self.owner, abs + translation, self.text_actions());
        }
    }

    fn extend_selection(&mut self, abs: DVec2) {
        self.selection_rehit = None;
        let rel = abs - self.canvas.origin;
        if let Some(endpoint) = self.handle_endpoint {
            if let (Some(point), Some(range)) =
                (self.canvas.offset_at_handle(rel), self.canvas.selection)
            {
                self.canvas.selection = Some(TextSelectionController::handle_range(
                    range, endpoint, point,
                ));
            }
        } else if let Some(point) = self.canvas.offset_at(rel) {
            self.canvas.selection = self
                .drag
                .extend(point, |unit| self.canvas.selection_span(unit, point));
        }
    }

    fn drag_selection(&mut self, point: DVec2, delta: DVec2) -> bool {
        self.extend_selection(point);
        let rel = point - self.canvas.origin;
        let horizontal = delta.x != 0.0 && self.canvas.scroll_region_at(rel, false).is_some();
        let vertical = delta.y != 0.0 && self.canvas.scroll_region_at(rel, true).is_some();
        if horizontal || vertical {
            let x = horizontal && self.inner_scroll(point, delta.x, false);
            let y = vertical && self.inner_scroll(point, delta.y, true);
            if x || y {
                // The clipped runs move on the next paint, not at scroll admission.
                self.selection_rehit = Some(point);
            }
            x || y
        } else if self.scroll_selection(delta.y) {
            self.extend_selection(point);
            true
        } else {
            false
        }
    }

    fn scroll_selection(&mut self, dy: f64) -> bool {
        let old = self.scroll_y;
        self.scroll_y = (old + dy).clamp(0.0, (self.height - self.area.size.y).max(0.0));
        self.canvas.origin.y += old - self.scroll_y;
        self.scroll_y != old
    }

    pub(super) fn handle_selection_handles(&mut self, cx: &mut Cx, event: &Event) -> bool {
        if !self.owner.is_valid(cx) {
            self.clear_selection(cx);
            return false;
        }
        if matches!(event, Event::TouchUpdate(update) if update.cancelled) {
            self.finish_drag(cx);
            self.show_actions = false;
        }
        if self.drag.is_active() {
            let (shift, viewport) = self.selection_viewport(cx);
            if let Some((abs, delta)) = self.drag.frame(cx, event, viewport) {
                if self.selection_rehit.is_some() || !self.drag_selection(abs - shift, delta) {
                    self.drag.stop_scroll();
                }
                return true;
            }
            if !self.drag.is_active() {
                self.show_actions = false;
            }
        }
        let Some(action) = self
            .selection_handles
            .as_mut()
            .and_then(|handles| handles.handle_event(cx, event, self.owner))
        else {
            return false;
        };
        self.finish_drag(cx);
        self.show_actions = false;
        if action.phase != TextHandlePhase::Cancel {
            self.handle_endpoint = Some(action.endpoint);
            let (shift, viewport) = self.selection_viewport(cx);
            let point = dvec2(
                action
                    .abs
                    .x
                    .clamp(viewport.pos.x, viewport.pos.x + viewport.size.x.max(0.0)),
                action
                    .abs
                    .y
                    .clamp(viewport.pos.y, viewport.pos.y + viewport.size.y.max(0.0)),
            );
            self.drag_selection(point - shift, action.scroll);
        }
        if action.phase == TextHandlePhase::End {
            self.handle_endpoint = None;
            self.selection_rehit = None;
            self.show_actions =
                TextInteraction::is_mobile() && self.canvas.selected_range().is_some();
        }
        self.owner.redraw(cx);
        true
    }

    fn action_at(&self, abs: DVec2) -> Option<&HitTarget> {
        self.canvas
            .hit_at(abs - self.canvas.origin)
            .filter(|target| !matches!(target, HitTarget::Image { .. }))
    }

    /// Returns (hand cursor, repaint needed).
    pub(super) fn hover(&mut self, abs: Option<DVec2>) -> (bool, bool) {
        let (hit, link) = match abs.and_then(|at| self.action_at(at)) {
            Some(HitTarget::Link { href, .. }) => (None, Some(href.clone())),
            Some(other) => (Some(hover_key(other)), None),
            None => (None, None),
        };
        let hand = hit.is_some() || link.is_some();
        let hovered = abs.is_some();
        let changed = self.state.hover_link != link
            || self.state.hover_hit != hit
            || self.state.hovered != hovered;
        self.state.hovered = hovered;
        self.state.hover_link = link;
        self.state.hover_hit = hit;
        (hand, changed)
    }

    fn inner_scroll(&mut self, abs: DVec2, delta: f64, vertical: bool) -> bool {
        if delta == 0.0 {
            return false;
        }
        let (offsets, extents) = if vertical {
            (&mut self.state.scroll_y, &self.state.extent_y)
        } else {
            (&mut self.state.scroll_x, &self.state.extent_x)
        };
        for key in self
            .canvas
            .scroll_regions_at(abs - self.canvas.origin, vertical)
        {
            let Some(max) = extents.get(key) else {
                continue;
            };
            let old = offsets.get(key).copied().unwrap_or(0.0);
            let next = (old + delta).clamp(0.0, *max);
            if next != old {
                offsets.insert(key.to_owned(), next);
                return true;
            }
        }
        false
    }

    pub(super) fn animate_scroll(&mut self, cx: &mut Cx, event: &Event, enabled: bool) -> bool {
        if !enabled {
            self.finish_drag(cx);
            return false;
        }
        let preparing = self.prepare_frame.is_event(event).is_some();
        let Some(delta) = self.touch_scroll.frame(cx, event) else {
            return preparing;
        };
        self.touch_scroll
            .apply_delta(&mut self.scroll_y, delta, self.height - self.area.size.y)
            || preparing
    }

    fn activate(&mut self, cx: &mut Cx, target: HitTarget) -> Option<String> {
        match target {
            HitTarget::Link { href, kind, .. } => {
                // Auto-detected path tokens can use :line instead of a fragment.
                if kind != FileLinkSourceType::Markdown
                    && let Some(path) = parse_inline_path_token(&href)
                    && let Some(line) = path.line_start
                {
                    return Some(format!("{}#L{line}", path.path));
                }
                return Some(href.to_string());
            }
            HitTarget::OpenFile(path) => return Some(path),
            HitTarget::Toggle(key) => self.state.toggle(&key),
            HitTarget::MarkdownTab { key, index } => self.state.select_markdown_tab(&key, index),
            HitTarget::Copy { key, text } => {
                cx.copy_to_clipboard(&text);
                self.state.copied.insert(key, Instant::now());
            }
            HitTarget::MermaidExport { .. } => {
                crate::features::timeline::mermaid::tap(&mut self.state, &target);
            }
            _ => {}
        }
        None
    }

    pub(super) fn handle_hit(&mut self, cx: &mut Cx, owner: Area, hit: &Hit) -> Option<String> {
        self.owner = owner;
        match hit {
            Hit::FingerDown(fe) if fe.device.mouse_button().is_some_and(|b| b.is_secondary()) => {
                self.finish_drag(cx);
                if let Some(point) = self.canvas.offset_at(fe.abs - self.canvas.origin) {
                    if !self
                        .canvas
                        .selected_range()
                        .is_some_and(|(a, b)| (a..=b).contains(&point))
                    {
                        self.canvas.selection = Some((point, point));
                    }
                    cx.claim_text_selection(self.owner);
                    self.owns_selection = true;
                    let (shift, _) = self.selection_viewport(cx);
                    cx.show_text_context_menu(self.owner, fe.abs + shift, self.text_actions());
                }
            }
            Hit::FingerDown(fe) if fe.device.is_primary_hit() => {
                self.finish_drag(cx);
                if self.height > self.area.size.y
                    && fe.abs.x > self.area.pos.x + self.area.size.x - 10.0
                {
                    self.thumb_drag = Some((fe.abs.y, self.scroll_y));
                    return None;
                }
                let rel = fe.abs - self.canvas.origin;
                if let Some(target) = self.canvas.hit_at(rel)
                    && let Some(bar) = BarDrag::press(target, rel, &mut self.state)
                {
                    self.inner_drag = Some(bar);
                    return None;
                }
                self.pressed = self.action_at(fe.abs).cloned();
                if fe.device.is_touch() {
                    // A second swipe can arrive as a double tap. Only a hold selects.
                    self.touch_scroll.handle_hit(hit);
                } else if self.pressed.as_ref().is_none_or(HitTarget::is_link) {
                    self.begin_selection(
                        cx,
                        fe.abs,
                        false,
                        TextSelectionUnit::from_taps(fe.tap_count),
                        fe.modifiers.shift,
                    );
                }
            }
            Hit::FingerLongPress(fe)
                if self.touch_scroll.is_dragging() && !self.touch_scroll.is_panning() =>
            {
                self.finish_drag(cx);
                self.begin_selection(cx, fe.abs, true, TextSelectionUnit::Word, false);
            }
            Hit::FingerMove(fe) => {
                if let Some((start_y, start_scroll)) = self.thumb_drag {
                    let h = self.area.size.y.max(1.0);
                    let max = (self.height - h).max(0.0);
                    let travel = (h - (h * h / self.height).max(24.0)).max(1.0);
                    self.scroll_y =
                        (start_scroll + (fe.abs.y - start_y) * max / travel).clamp(0.0, max);
                    return None;
                }
                if let Some(bar) = &self.inner_drag {
                    bar.drag_to(fe.abs - self.canvas.origin, &mut self.state);
                    return None;
                }
                let delta = fe.abs - fe.abs_start;
                if delta.length() >= TAP_COUNT_DISTANCE {
                    self.pressed = None;
                }
                if self.touch_x.is_some()
                    || (self.touch_scroll.is_dragging()
                        && !self.touch_scroll.is_panning()
                        && delta.x.abs() >= TAP_COUNT_DISTANCE
                        && delta.x.abs() > delta.y.abs()
                        && self
                            .canvas
                            .scroll_region_at(fe.abs_start - self.canvas.origin, false)
                            .is_some())
                {
                    self.touch_scroll.reset();
                    let previous = self.touch_x.replace(fe.abs.x).unwrap_or(fe.abs_start.x);
                    self.inner_scroll(fe.abs_start, previous - fe.abs.x, false);
                    return None;
                }
                if let Some(dy) = self.touch_scroll.handle_hit(hit) {
                    if !self.inner_scroll(fe.abs_start, dy, true) {
                        self.touch_scroll.apply_delta(
                            &mut self.scroll_y,
                            dy,
                            self.height - self.area.size.y,
                        );
                    }
                    return None;
                }
                if self.drag.is_active() {
                    let (shift, viewport) = self.selection_viewport(cx);
                    if let Some(abs) = self.drag.pointer(cx, fe.abs + shift, viewport) {
                        self.show_actions = false;
                        self.extend_selection(abs - shift);
                    }
                }
            }
            Hit::FingerUp(fe) => {
                let panned = self.touch_scroll.release(fe.time);
                self.touch_x = None;
                self.thumb_drag = None;
                self.inner_drag = None;
                self.state.dragging_bar = None;
                let pressed = self.pressed.take();
                let held = self.drag.is_active() && self.drag.is_touch();
                self.drag.finish(cx);
                self.selection_rehit = None;
                if held {
                    self.show_actions =
                        TextInteraction::is_mobile() && self.canvas.selected_range().is_some();
                    return None;
                }
                if panned
                    || !fe.was_tap()
                    || !fe.device.is_primary_hit()
                    || !fe.is_over
                    || !self.area.contains(fe.abs)
                {
                    return None;
                }
                if fe.device.is_touch() {
                    self.clear_selection(cx);
                }
                if let Some(target) = pressed
                    && (!target.is_link() || self.canvas.selected_range().is_none())
                    && self.action_at(fe.abs) == Some(&target)
                {
                    return self.activate(cx, target);
                }
            }
            Hit::FingerScroll(fe) => {
                self.touch_scroll.reset();
                self.inner_scroll(fe.abs, fe.scroll.x, false);
                if !self.inner_scroll(fe.abs, fe.scroll.y, true) {
                    self.scroll_selection(fe.scroll.y);
                }
            }
            Hit::TextCopy(ce) | Hit::TextCut(ce) => {
                self.canvas.copy_selection(ce);
            }
            Hit::KeyDown(ke)
                if matches!(
                    TextEditShortcut::resolve(ke.key_code, ke.modifiers),
                    Some(TextEditShortcut::SelectAll)
                ) =>
            {
                if self.canvas.source_len() != 0 {
                    self.finish_drag(cx);
                    self.canvas.selection = Some((0, self.canvas.source_len()));
                    self.touch_selection = TextInteraction::is_mobile();
                    self.show_actions = self.touch_selection;
                    cx.claim_text_selection(self.owner);
                    self.owns_selection = true;
                }
            }
            Hit::KeyDown(ke) if ke.key_code == KeyCode::Escape => self.clear_selection(cx),
            Hit::KeyFocusLost(_) => self.clear_selection(cx),
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::features::files::kit::Kit;
    #[cfg(target_os = "linux")]
    use makepad_widgets::makepad_draw::event::FingerLongPressEvent;

    #[cfg(target_os = "linux")]
    #[test]
    fn source_scroll_paints_only_local_glyphs_and_keeps_the_selected_prefix() {
        use crate::features::files::editor::view::{EditorLook, SourceEditor};
        use makepad_widgets::makepad_draw::CxDraw;

        let mut cx = Cx::new(Box::new(|_, _| {}));
        crate::app::App::register_main_module(&mut cx);
        crate::app::live_design(&mut cx);
        cx.live_expand();
        cx.live_scan_dependencies();
        cx.native_load_dependencies();
        let module = Kit::live_type_info(&mut cx).module_id;
        let mut kit = Kit::new_from_module(&mut cx, module, live_id!(FilesKit)).unwrap();
        let pass = Pass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(400.0, 160.0));
        let mut list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&pass, Some(1.5));
        list.begin_always(&mut draw);
        let mut draw = Cx2d::new(&mut draw);
        draw.begin_pass_sized_turtle(Layout::default());
        let area = rect(40.0, 20.0, 180.0, 90.0);
        let text = "한A\tB".repeat(1024);
        let mut editor = SourceEditor::new(text.clone(), "file.txt", "scroll".into(), false);
        let look = EditorLook {
            font_size: 14.0,
            compact: false,
            wrap: false,
            highlighting: false,
            syntax: [Vec4::default(); 20],
            palette: crate::theme::current_palette(),
        };
        editor.select(0, text.len() / 2);
        editor.draw(&mut draw, &mut kit, area, &look, Area::Empty);
        draw.end_pass_sized_turtle();
        list.end(&mut draw);
        draw.end_pass(&pass);

        let drawer = &kit.painter.text_regular;
        let glyphs: usize = drawer
            .draw_areas()
            .map(|a| match a {
                Area::Instance(i) => i.instance_count,
                _ => 0,
            })
            .sum();
        assert!((1..64).contains(&glyphs), "{glyphs}");
        let full = drawer.area().rect(&draw);
        assert!(full.pos.x < -area.size.x);
        assert!(full.pos.x + full.size.x > area.pos.x + area.size.x);
        assert_eq!(editor.buffer.selected_text(), &text[..text.len() / 2]);
    }

    #[test]
    fn front_matter_table_and_body() {
        let (rows, body) =
            front_matter("---\ntitle: Hello\ntags: [a, b]\nnested: {x: 1}\n---\n# Body\n");
        assert_eq!(rows[0], ("title".to_owned(), "Hello".to_owned()));
        assert_eq!(rows[1], ("tags".to_owned(), "a, b".to_owned()));
        assert!(rows[2].1.contains("\"x\": 1"));
        assert_eq!(body, "# Body\n");
        let (rows, body) = front_matter("---\n: [\n---\nx");
        assert!(rows.is_empty());
        assert_eq!(body, "---\n: [\n---\nx");
        let (rows, _) = front_matter("no front matter");
        assert!(rows.is_empty());
    }

    fn target() -> FileTarget {
        FileTarget {
            host_id: "host".into(),
            workspace_id: "workspace".into(),
            cwd: "/project".into(),
            path: "docs/readme.md".into(),
            location: None,
        }
    }

    #[test]
    fn nested_document_uses_the_file_directory_for_images_and_drops_old_gestures() {
        use crate::features::timeline::images::{ImageSource, resolve_image_source};
        let mut panel = Panel::new(4000.0);
        let text = "![logo](logo%20large.png?2)";
        panel
            .preview
            .prepare(&mut panel.cx, (1, 0), text, &target());
        assert_eq!(
            resolve_image_source("logo%20large.png?2", Some(&panel.preview.directory)),
            Some(ImageSource::File {
                cwd: "/project/docs".into(),
                path: "logo large.png".into()
            })
        );
        panel.hit(touch_down(PRESS, 1.0, 1));
        panel
            .preview
            .prepare(&mut panel.cx, (1, 0), text, &target());
        swipe_up(&mut panel, PRESS);
        assert_eq!(panel.preview.scroll_y, 300.0);
        panel
            .preview
            .prepare(&mut panel.cx, (1, 1), "# Fresh", &target());
        swipe_up(&mut panel, PRESS);
        assert_eq!(panel.preview.scroll_y, 300.0);
    }

    /// The files panel as Makepad runs it: `Cx2d::add_aligned_rect_area` issues the widget a
    /// new `Area` (stamped with the pass's redraw id) on every repaint, and every finger event
    /// repaints it (`FileView::hit` reports them all as changes).
    struct Panel {
        cx: Cx,
        list: DrawList,
        area: Area,
        preview: MarkdownPreview,
    }

    impl Panel {
        fn new(document_height: f64) -> Self {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let list = DrawList::new(&mut cx);
            // Parent alignment moved the panel after drawing at (0, 0).
            let owner = rect(40.0, 220.0, 357.0, 760.0);
            cx.draw_lists[list.id()].rect_areas.push(CxRectArea {
                rect: owner,
                draw_clip: (owner.pos, owner.pos + owner.size),
            });
            let preview = MarkdownPreview {
                area: rect(0.0, 96.0, 357.0, 600.0),
                height: document_height,
                touch_scroll: crate::common::widgets::touch_scroll(),
                ..Default::default()
            };
            let mut panel = Panel {
                cx,
                list,
                area: Area::Empty,
                preview,
            };
            panel.repaint();
            panel
        }
        #[cfg(target_os = "linux")]
        fn document(source: &str) -> Self {
            Self::document_with(source, |_, _| false)
        }

        #[cfg(target_os = "linux")]
        fn document_with(
            source: &str,
            mut redraw: impl FnMut(&mut Cx, &mut MarkdownPreview) -> bool,
        ) -> Self {
            use makepad_widgets::makepad_draw::CxDraw;
            let mut panel = Self::new(0.0);
            let cx = &mut panel.cx;
            ChatKit::register_main_module(cx);
            crate::app::live_design(cx);
            cx.live_expand();
            cx.live_scan_dependencies();
            cx.native_load_dependencies();
            let mut kit = ChatKit::new_local(cx);
            let pass = Pass::new(cx);
            pass.set_size(cx, dvec2(400.0, 760.0));
            let mut root = DrawList2d::new(cx);
            panel.preview.prepare(cx, (1, 0), source, &target());
            let deadline = Instant::now() + std::time::Duration::from_secs(5);
            while !panel.preview.ready() || redraw(cx, &mut panel.preview) {
                assert!(
                    Instant::now() < deadline,
                    "document preparation did not finish"
                );
                crate::features::timeline::highlight::poll(cx);
                let event = DrawEvent::default();
                let mut draw = CxDraw::new(cx, &event);
                draw.begin_pass(&pass, Some(1.0));
                root.begin_always(&mut draw);
                let mut draw = Cx2d::new(&mut draw);
                draw.begin_pass_sized_turtle(Layout::default());
                panel.preview.draw(
                    &mut draw,
                    &mut kit,
                    panel.preview.area,
                    panel.area,
                    None,
                    "host",
                    psess_highlight::SyntaxThemeId::One,
                );
                draw.end_pass_sized_turtle();
                root.end(&mut draw);
                draw.end_pass(&pass);
                std::thread::yield_now();
            }
            // The fixture's owner rectangle already includes the post-draw
            // translation; the preview was painted at the unshifted origin.
            panel.preview.owner_draw_pos = DVec2::default();
            panel.repaint();
            panel
        }

        fn repaint(&mut self) {
            self.cx.redraw_id += 1;
            let draw_list_id = self.list.id();
            self.cx.draw_lists[draw_list_id].redraw_id = self.cx.redraw_id;
            let area = Area::Rect(RectArea {
                draw_list_id,
                rect_id: 0,
                redraw_id: self.cx.redraw_id,
            });
            self.cx.update_area_refs(self.area, area);
            self.area = area;
            self.preview.owner = area;
        }

        fn hit(&mut self, hit: Hit) {
            self.preview.handle_hit(&mut self.cx, self.area, &hit);
            self.repaint();
        }
    }

    const PRESS: DVec2 = DVec2 { x: 180.0, y: 560.0 };

    fn touch_down(abs: DVec2, time: f64, tap_count: u32) -> Hit {
        Hit::FingerDown(FingerDownEvent {
            window_id: WindowId(0, 0),
            abs,
            digit_id: live_id_num!(touch, 1).into(),
            device: DigitDevice::Touch { uid: 1 },
            tap_count,
            modifiers: KeyModifiers::default(),
            time,
            rect: rect(0.0, 0.0, 357.0, 760.0),
        })
    }

    fn touch_move(start: DVec2, abs: DVec2, time: f64) -> Hit {
        Hit::FingerMove(FingerMoveEvent {
            window_id: WindowId(0, 0),
            abs,
            abs_start: start,
            digit_id: live_id_num!(touch, 1).into(),
            device: DigitDevice::Touch { uid: 1 },
            tap_count: 1,
            modifiers: KeyModifiers::default(),
            time,
            rect: rect(0.0, 0.0, 357.0, 760.0),
            is_over: true,
        })
    }

    fn touch_up(start: DVec2, abs: DVec2, time: f64) -> Hit {
        Hit::FingerUp(FingerUpEvent {
            window_id: WindowId(0, 0),
            abs,
            abs_start: start,
            capture_time: 0.0,
            time,
            digit_id: live_id_num!(touch, 1).into(),
            device: DigitDevice::Touch { uid: 1 },
            has_long_press_occurred: false,
            tap_cancelled: true,
            tap_count: 1,
            modifiers: KeyModifiers::default(),
            rect: rect(0.0, 0.0, 357.0, 760.0),
            is_over: true,
            is_sweep: false,
        })
    }

    /// Ten 30px upward steps of a finger, one per frame.
    fn swipe_up(panel: &mut Panel, start: DVec2) -> DVec2 {
        let mut abs = start;
        for step in 1..=10 {
            abs = dvec2(start.x, start.y - 30.0 * step as f64);
            panel.hit(touch_move(start, abs, 0.016 * step as f64));
        }
        abs
    }

    #[test]
    fn touch_pan_and_fling_survive_the_repaints_they_cause() {
        let mut panel = Panel::new(4000.0);
        panel.hit(touch_down(PRESS, 0.0, 1));
        let end = swipe_up(&mut panel, PRESS);
        assert_eq!(panel.preview.scroll_y, 300.0);
        panel.hit(touch_up(PRESS, end, 0.17));
        assert!(panel.preview.touch_scroll.is_flinging());

        // A replaced document does end the gesture made on the previous one.
        panel.hit(touch_down(PRESS, 1.0, 1));
        panel
            .preview
            .prepare(&mut panel.cx, (1, 0), "# Other", &target());
        swipe_up(&mut panel, PRESS);
        assert_eq!(panel.preview.scroll_y, 300.0);
    }

    #[test]
    fn scrollbar_thumb_drag_survives_the_repaints_it_causes() {
        let mut panel = Panel::new(4000.0);
        let thumb = dvec2(353.0, 110.0);
        panel.hit(touch_down(thumb, 0.0, 1));
        panel.hit(touch_move(thumb, dvec2(353.0, 140.0), 0.016));
        panel.hit(touch_move(thumb, dvec2(353.0, 170.0), 0.032));
        assert_eq!(panel.preview.scroll_y, 60.0 * 4000.0 / 600.0);
    }

    #[cfg(target_os = "linux")]
    mod rendered {
        use super::*;

        fn select_all(panel: &mut Panel) {
            panel.preview.canvas.selection = Some((0, panel.preview.canvas.source_len()));
        }

        #[test]
        fn linked_image_loading_and_fallback_stay_navigable_and_copyable() {
            let mut panel = Panel::document(
                "start [![Guide](guide.png)](guide.md) [![Unavailable](ftp://example.org/b.png)](other.md) ![](foo:bad) end",
            );
            let canvas = &panel.preview.canvas;
            for href in ["guide.md", "other.md"] {
                let bounds = canvas
                    .hits
                    .iter()
                    .find_map(|(rect, target)| {
                        matches!(target, HitTarget::Link {href: link, ..} if link.as_ref() == href)
                            .then_some(*rect)
                    })
                    .unwrap();
                assert!(
                    matches!(canvas.hit_at(bounds.center()), Some(HitTarget::Link { href: link, .. }) if link.as_ref() == href)
                );
            }
            select_all(&mut panel);
            let html = panel.preview.canvas.selected_html().unwrap();
            // Clipboard HTML never exposes a host-relative path as an image URL.
            assert!(html.contains("<a href=\"guide.md\">Guide</a>"), "{html}");
            assert!(
                html.contains("<a href=\"other.md\">Unavailable</a>"),
                "{html}"
            );
            assert!(
                panel
                    .preview
                    .canvas
                    .selected_text()
                    .unwrap()
                    .contains(&crate::common::tr("message.attachments.imageLoadFailed"))
            );
        }

        #[test]
        fn collapsing_details_clears_the_hidden_selection() {
            let mut phase = 0;
            let panel = Panel::document_with(
                "<details>\n<summary>More</summary>\n\nhidden text\n\n</details>\n\nvisible",
                |cx, preview| {
                    if phase == 2 {
                        return false;
                    }
                    if phase == 1 {
                        preview.canvas.selection = Some((0, preview.canvas.source_len()));
                        assert!(
                            preview
                                .canvas
                                .selected_text()
                                .unwrap()
                                .contains("hidden text")
                        );
                    }
                    let action = preview
                        .canvas
                        .hits
                        .iter()
                        .find_map(|(_, target)| {
                            matches!(target, HitTarget::Toggle(_)).then(|| target.clone())
                        })
                        .unwrap();
                    preview.activate(cx, action);
                    phase += 1;
                    true
                },
            );
            assert!(panel.preview.canvas.selection.is_none());
            assert!(!panel.preview.text_actions().copy);
        }

        #[test]
        fn selecting_past_a_table_edge_scrolls_and_rehits_the_revealed_text() {
            let mut before = None;
            let source = format!("| first | second | third |\n|---|---|---|\n{}", "| aaaaaaaaaaaaaaaaaaaaaaaaa | bbbbbbbbbbbbbbbbbbbbbbbb | cccccccccccccccccccccccc |\n".repeat(9));
            let panel = Panel::document_with(&source, |cx, preview| {
                if before.is_some() {
                    return false;
                }
                let pane = preview
                    .canvas
                    .hits
                    .iter()
                    .find_map(|(rect, target)| {
                        matches!(target, HitTarget::ScrollX(_))
                            .then_some(rect.translate(preview.canvas.origin))
                    })
                    .unwrap();
                let left = dvec2(pane.pos.x + 1.0, pane.center().y);
                let right = dvec2(pane.pos.x + pane.size.x - 1.0, pane.center().y);
                preview.begin_selection(cx, left, false, TextSelectionUnit::Character, false);
                let (_, viewport) = preview.selection_viewport(cx);
                assert!(viewport.size.x < preview.area.size.x);
                assert!(preview.drag_selection(right, dvec2(100.0, 0.0)));
                before = Some(preview.canvas.selected_text().unwrap().len());
                true
            });
            assert!(panel.preview.canvas.selected_text().unwrap().len() > before.unwrap());
        }

        #[test]
        fn desktop_hover_exposes_the_code_copy_button() {
            let mut phase = 0;
            let panel = Panel::document_with("```\nexample\n```", |_, preview| {
                phase += 1;
                match phase {
                    1 => preview.area.size.x = 900.0,
                    2 => {
                        assert!(
                            !preview
                                .canvas
                                .hits
                                .iter()
                                .any(|(_, t)| matches!(t, HitTarget::Copy { .. }))
                        );
                        assert!(preview.hover(Some(preview.area.center())).1);
                    }
                    _ => return false,
                }
                true
            });
            assert!(
                panel
                    .preview
                    .canvas
                    .hits
                    .iter()
                    .any(|(_, t)| matches!(t, HitTarget::Copy { .. }))
            );
        }

        #[test]
        fn completing_a_diagram_moves_following_rows_in_a_projected_preview() {
            use crate::features::timeline::mermaid;
            let source = format!(
                "```mermaid\ngraph TD\nA --> B --> C --> D\n```\n\n{}",
                "paragraph\n\n".repeat(60)
            );
            let mut before = None;
            let panel = Panel::document_with(&source, |cx, preview| {
                if before.is_some() {
                    return false;
                }
                before = Some(preview.canvas.runs.last().unwrap().origin.y);
                let epoch = mermaid::epoch();
                let deadline = Instant::now() + std::time::Duration::from_secs(5);
                while mermaid::epoch() == epoch {
                    assert!(Instant::now() < deadline, "diagram did not render");
                    mermaid::handle_event(cx, &Event::Signal);
                    std::thread::yield_now();
                }
                true
            });
            assert_ne!(
                panel.preview.canvas.runs.last().unwrap().origin.y,
                before.unwrap()
            );
        }

        #[test]
        fn preview_select_all_copies_rendered_link_text_and_ignores_altgr() {
            let mut panel = Panel::document("한글 [guide](guide.md)\n\n`code`");
            let select_all = |alt| {
                Hit::KeyDown(KeyEvent {
                    key_code: KeyCode::KeyA,
                    modifiers: KeyModifiers {
                        control: true,
                        alt,
                        ..Default::default()
                    },
                    ..Default::default()
                })
            };
            panel.hit(select_all(true));
            assert!(!panel.preview.text_actions().copy);
            panel.hit(select_all(false));
            let caps = panel.preview.text_actions();
            assert!(caps.copy && caps.select_all && !caps.cut && !caps.paste);
            let clip = TextClipboardEvent::default();
            panel.hit(Hit::TextCopy(clip.clone()));
            assert_eq!(clip.response.borrow().as_deref(), Some("한글 guide\ncode"));
            let html = clip.html_response.take().unwrap();
            assert!(html.starts_with("<p>한글 <a href=\"guide.md\">guide</a></p><p><code style="));
            assert!(html.ends_with(">code</code></p>"));
            panel.hit(Hit::KeyDown(KeyEvent {
                key_code: KeyCode::Escape,
                ..Default::default()
            }));
            assert!(panel.preview.canvas.selected_text().is_none());
        }

        #[test]
        fn relative_links_and_disclosures_are_live_in_the_file_panel() {
            let mut panel = Panel::document(
                "[guide](guide.md#L3) https://example.org\n\n<details>\n<summary>More</summary>\n\nhidden\n\n</details>",
            );
            let hit = |target: &HitTarget| match target {
                HitTarget::Link { href, .. } => Some(href.to_string()),
                _ => None,
            };
            let links: Vec<_> = panel
                .preview
                .canvas
                .hits
                .iter()
                .filter_map(|(_, t)| hit(t))
                .collect();
            assert!(links.iter().any(|link| link == "https://example.org"));
            let click = |panel: &mut Panel, at| {
                let Hit::FingerDown(mut down) = touch_down(at, 0.0, 1) else {
                    unreachable!()
                };
                let Hit::FingerUp(mut up) = touch_up(at, at, 0.1) else {
                    unreachable!()
                };
                down.device = DigitDevice::Mouse {
                    button: MouseButton::PRIMARY,
                };
                up.device = down.device.clone();
                up.tap_cancelled = false;
                panel.hit(Hit::FingerDown(down));
                let action =
                    panel
                        .preview
                        .handle_hit(&mut panel.cx, panel.area, &Hit::FingerUp(up));
                action
            };
            let at = panel.preview.canvas.origin
                + panel
                    .preview
                    .canvas
                    .hits
                    .iter()
                    .find(|(_, t)| hit(t).as_deref() == Some("guide.md#L3"))
                    .unwrap()
                    .0
                    .center();
            assert_eq!(click(&mut panel, at).as_deref(), Some("guide.md#L3"));
            let (r, key) = panel
                .preview
                .canvas
                .hits
                .iter()
                .find_map(|(r, t)| match t {
                    HitTarget::Toggle(key) => Some((*r, key.clone())),
                    _ => None,
                })
                .unwrap();
            let at = panel.preview.canvas.origin + r.center();
            let before = panel.preview.state.is_expanded(&key, false);
            click(&mut panel, at);
            assert_ne!(panel.preview.state.is_expanded(&key, false), before);
        }

        #[test]
        fn copy_keeps_complex_reference_labels_and_adjacent_link_boundaries() {
            let mut panel = Panel::document(
                "3. first\n4. [**‘버전’**을][ref][more](guide.md)\n\n[ref]: guide.md",
            );
            select_all(&mut panel);
            let html = panel.preview.canvas.selected_html().unwrap();
            assert!(html.contains("<li value=\"4\"><p><a href=\"guide.md\"><strong>‘버전’</strong>을</a><a href=\"guide.md\">more</a>"), "{html}");
        }

        #[test]
        fn copy_includes_only_images_and_rules_crossed_by_the_selection() {
            let mut panel = Panel::document(
                "![front](https://example.org/a)text![back](https://example.org/b)\n\n---\n\nend",
            );
            panel.preview.canvas.selection = Some((0, 3));
            assert_eq!(
                panel.preview.canvas.selected_html().as_deref(),
                Some("<p>tex</p>")
            );
            select_all(&mut panel);
            let html = panel.preview.canvas.selected_html().unwrap();
            assert_eq!(html.matches("<img ").count(), 2, "{html}");
            assert!(html.contains("<hr>"));
        }

        #[test]
        fn read_only_copy_and_cut_offer_tabular_text_and_clipped_html() {
            let mut panel = Panel::document(
                "| Name | Description | Count |\n| :--- | --- | ---: |\n| **alpha** | | 12 |\n| beta | *more* | 34 |",
            );
            select_all(&mut panel);
            let clip = TextClipboardEvent::default();
            panel.hit(Hit::TextCopy(clip.clone()));
            assert_eq!(
                clip.response.take().unwrap(),
                "Name\tDescription\tCount\nalpha\t\t12\nbeta\tmore\t34"
            );
            let html = clip.html_response.take().unwrap();
            assert!(html.contains("<thead><tr><th ") && html.contains("<em>more</em>"));
            panel.preview.canvas.selection = Some((
                panel.preview.canvas.runs[5].offset + 1,
                panel.preview.canvas.runs[3].offset + 1,
            ));
            panel.hit(Hit::TextCut(clip.clone()));
            assert_eq!(clip.response.take().unwrap(), "lpha\t\t1");
            let html = clip.html_response.take().unwrap();
            assert!(html.starts_with("<table style=\"border-collapse:collapse\"><tbody><tr>"));
            assert_eq!(html.matches("<td ").count(), 3);
            assert!(html.contains("text-align:left\"><strong>lpha</strong>"));
            assert!(html.ends_with("text-align:right\">1</td></tr></tbody></table>"));
        }

        #[test]
        fn copy_keeps_front_matter_lists_and_verbatim_code() {
            let mut panel = Panel::document(
                "---\ntitle: Sample\n---\n## Title\n\n- [x] **done**\n\n```rust\nlet x = 1 < 2;\nnext\n```",
            );
            select_all(&mut panel);
            assert_eq!(
                panel.preview.canvas.selected_text().unwrap(),
                "title\tSample\nTitle\ndone\nlet x = 1 < 2;\nnext"
            );
            let html = panel.preview.canvas.selected_html().unwrap();
            assert!(html.contains(
                "</table><h2>Title</h2><ul><li><input type=\"checkbox\" disabled checked>"
            ));
            assert!(!html.contains('☑'));
            assert!(
                html.ends_with(
                    "<code class=\"language-rust\">let x = 1 &lt; 2;\nnext</code></pre>"
                )
            );
        }

        #[test]
        fn metadata_is_literal_even_when_it_looks_like_markdown() {
            let mut panel = Panel::document(
                "---\ntitle: '**not bold** | [plain](a.md)'\ntags: [x, y]\n---\n# Body\n\n**bold**",
            );
            select_all(&mut panel);
            assert_eq!(
                panel.preview.canvas.selected_text().as_deref(),
                Some("title\t**not bold** | [plain](a.md)\ntags\tx, y\nBody\nbold")
            );
            let html = panel.preview.canvas.selected_html().unwrap();
            assert!(html.contains("**not bold** | [plain](a.md)</td>"), "{html}");
            assert!(html.contains("</table><h1>Body</h1><p><strong>bold</strong></p>"));
        }

        #[test]
        fn triple_click_drag_reverses_across_runs_without_losing_the_starting_paragraph() {
            let mut panel = Panel::document("before text\n\n한글 **middle**\n\nafter text");
            let at = |i: usize| panel.preview.canvas.origin + panel.preview.canvas.runs[i].origin;
            let (first, middle, last) = (at(0), at(1), at(2));
            let mouse = DigitDevice::Mouse {
                button: MouseButton::PRIMARY,
            };
            let Hit::FingerDown(mut down) = touch_down(middle, 0.0, 3) else {
                unreachable!()
            };
            down.device = mouse.clone();
            panel.hit(Hit::FingerDown(down));
            assert_eq!(
                panel.preview.canvas.selected_text().as_deref(),
                Some("한글 middle\n")
            );
            for (target, expected) in [
                (first, "before text\n한글 middle\n"),
                (last, "한글 middle\nafter text"),
            ] {
                let Hit::FingerMove(mut moved) = touch_move(middle, target, 0.1) else {
                    unreachable!()
                };
                moved.device = mouse.clone();
                panel.hit(Hit::FingerMove(moved));
                assert_eq!(
                    panel.preview.canvas.selected_text().as_deref(),
                    Some(expected)
                );
            }
        }

        #[test]
        fn held_word_survives_stationary_moves_and_extends_instead_of_panning() {
            let mut panel = Panel::document("first\n\nmiddle\n\nlast");
            let start = panel.preview.canvas.origin + panel.preview.canvas.runs[1].origin;
            panel.hit(touch_down(start, 0.0, 1));
            panel.hit(Hit::FingerLongPress(FingerLongPressEvent {
                window_id: WindowId(0, 0),
                abs: start,
                capture_time: 0.0,
                time: 0.5,
                digit_id: live_id_num!(touch, 1).into(),
                device: DigitDevice::Touch { uid: 1 },
                rect: panel.preview.area,
            }));
            panel.hit(touch_move(start, start, 0.51));
            assert_eq!(
                panel.preview.canvas.selected_text().as_deref(),
                Some("middle")
            );
            let end = dvec2(start.x, panel.preview.area.pos.y);
            panel.hit(touch_move(start, end, 0.6));
            panel.hit(touch_up(start, end, 0.7));
            assert_eq!(
                panel.preview.canvas.selected_text().as_deref(),
                Some("first\nmiddle")
            );
            assert!(!panel.preview.touch_scroll.is_flinging());
        }

        #[test]
        fn document_with_tables_scrolls_from_a_second_touch_on_the_same_cell() {
            let mut source = String::from(
                "# 수집기 부하 TC\n\n`collector.load` 설정은 [문서](guide.md)를 따른다.\n\n## 시나리오\n\n| 항목 | 값 | 근거 |\n|---|---|---|\n",
            );
            for row in 0..60 {
                source.push_str(&format!(
                "| `collector.queue.capacity.{row}` | `{}` | `QueueProperties#capacity` 기본값 |\n",
                row * 1000
            ));
            }
            let mut panel = Panel::document(&source);
            // The extent the thumb and the scroll limit share reaches the last table row.
            let last_row = panel.preview.canvas.runs.last().unwrap().origin.y;
            assert!(
                last_row > panel.preview.area.size.y + 300.0 && panel.preview.height > last_row
            );

            // A second swipe starting where the previous one did arrives as a double tap; on a
            // touch screen it pans (a long press selects), it does not select the word under it.
            panel.hit(touch_down(PRESS, 0.2, 2));
            swipe_up(&mut panel, PRESS);
            assert_eq!(panel.preview.scroll_y, 300.0);
            assert!(panel.preview.canvas.selection.is_none());
            select_all(&mut panel);
            assert!(
                panel
                    .preview
                    .canvas
                    .selected_text()
                    .unwrap()
                    .contains("collector.queue.capacity.59")
            );
        }
    }
}
