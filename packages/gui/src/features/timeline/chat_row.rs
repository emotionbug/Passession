//! One virtualized stream row (PortalList item): paints its `RowItem` with
//! the immediate-mode painters into its own draw list (backgrounds under
//! text), keeps its selectable text and hit regions, and handles hover,
//! selection and copy, inline toggles, code/detail scrolling and the question
//! answer field. Everything that needs the panel (links, sheets, menus,
//! permission responses) is posted as a [`ChatRowEvent`].

use super::canvas::*;
use super::context_menu::CopiedSelection;
use super::indicator::Indicators;
use super::paint::{Draw, RowState, now_seconds};
use super::permission;
use super::rows::{RowContext, RowItem, RowKind, draw_row};
use super::scrollbar;
use crate::common::widgets::PTextFieldWidgetRefExt;
use crate::common::{FileLinkIntent, UiContext, UiEffect};
use makepad_widgets::makepad_draw::event::{DigitDevice, TAP_COUNT_DISTANCE, TouchState};
use makepad_widgets::scroll_bars::TouchScroll;
use makepad_widgets::*;
use psess_gui_platform::webview::{WebTheme, WebView, WebViewEvent};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

/// How long a hidden form keeps its web view (and what was typed) before it is closed.
const HIDDEN_FORM_LIFETIME: f64 = 30.0;

/// The web view of an OMP `ask` form card, placed over the card by the row.
struct FormView {
    request: String,
    view: WebView,
    /// The colours and text size the page was last given.
    theme: WebTheme,
    /// Pumps the view while it is shown.
    pump: Timer,
    /// Closes the view when it stays hidden.
    expiry: Timer,
}

live_design! {
    use link::theme::*;
    use link::widgets::*;
    use crate::theme::*;
    use crate::common::widgets::*;
    use crate::features::timeline::canvas::*;

    pub ChatRow = {{ChatRow}} {
        width: Fill, height: Fit,
        kit: <ChatKit> {}
        answer: <PTextField> { width: Fill, height: Fit }
    }
}

/// What a row asks of its panel.
#[derive(Clone, Debug)]
pub struct ChatRowEvent {
    pub panel: u64,
    pub row: String,
    pub kind: RowEventKind,
}

#[derive(Clone, Debug)]
pub enum RowEventKind {
    /// A tap on a hit target; `rect` is its absolute rect (menu anchors).
    Tap {
        target: HitTarget,
        rect: Rect,
        intent: FileLinkIntent,
    },
    ContextMenu {
        at: DVec2,
        link: Option<HitTarget>,
        selection: Option<std::sync::Arc<CopiedSelection>>,
    },
    /// The question card's primary button on its last question / dismiss.
    Answer { key: String, dismiss: bool },
    /// Content-signed edge movement while this row owns selection.
    SelectionScroll { index: usize, delta: f64 },
    /// A wheel turn over the row's web view, which the page does not use (content-signed).
    Wheel { delta: f64 },
    /// The row's top edge should be brought on screen if it is above it.
    RevealTop,
}

/// The model a row paints, shared with the panel.
#[derive(Clone)]
pub struct RowModel {
    pub panel: u64,
    pub index: usize,
    pub item: RowItem,
    pub ctx: Rc<RowContext>,
    pub state: Rc<RefCell<RowState>>,
}

/// Measurement and paint have separate validity: moving a row changes its clipped
/// paint, not its intrinsic height. Never use a transcript-wide revision here.
#[derive(Default)]
struct RowCache {
    measurement: Option<Measurement>,
    paint_dirty: bool,
    layout_pending: bool,
    viewport: Option<Rect>,
}

#[derive(Clone, Copy)]
struct Measurement {
    width: f64,
    theme_epoch: u64,
    revision: u64,
    height: f64,
}

impl RowCache {
    fn invalidate(&mut self) {
        self.measurement = None;
        self.paint_dirty = true;
    }

    fn height(&self, width: f64, theme_epoch: u64, revision: u64, dirty: bool) -> Option<f64> {
        // A visible draw driven by scrolling can collect completed worker
        // work now, without waiting for a separate dirty-row clock tick.
        if self.layout_pending {
            return None;
        }
        self.measurement
            .filter(|measured| {
                !dirty
                    && measured.width == width
                    && measured.theme_epoch == theme_epoch
                    && measured.revision == revision
            })
            .map(|measured| measured.height)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    None,
    /// Touch down over an inner scroll region; the axis is chosen once the
    /// finger has moved past the tap distance.
    Pending,
    /// Touch drag of a horizontal scroll region.
    ScrollX,
    /// Touch drag of a vertically capped region that could move that way.
    ScrollY,
    /// Mouse or touch drag of a scroll bar thumb (`bar_drag`).
    Bar,
}

struct SelectionRehit {
    point: DVec2,
    /// A PortalList request may be declined by the panel or clamped at layout.
    timeline_y: Option<f64>,
}

#[derive(Live, LiveHook, Widget)]
pub struct ChatRow {
    #[redraw]
    #[rust]
    area: Area,
    #[walk]
    walk: Walk,
    #[live]
    kit: ChatKit,
    #[live]
    answer: WidgetRef,
    #[rust(DrawList2d::new(cx))]
    draw_list: DrawList2d,
    #[rust(DrawList2d::new(cx))]
    composition: DrawList2d,
    #[rust]
    indicators: Indicators,
    #[rust]
    canvas: Canvas,
    #[rust]
    model: Option<RowModel>,
    #[rust]
    answer_field: Option<permission::AnswerField>,
    #[rust]
    form: Option<FormView>,
    #[rust]
    pressed: Option<(HitTarget, Rect)>,
    #[rust]
    touch_uid: Option<u64>,
    #[rust(Drag::None)]
    drag: Drag,
    #[rust]
    drag_key: String,
    /// The axis of `drag_key`, kept after release for the fling.
    #[rust]
    drag_vertical: bool,
    /// Absolute position and time of the pending touch.
    #[rust]
    drag_start: (DVec2, f64),
    #[rust(crate::common::widgets::touch_scroll())]
    touch_scroll: TouchScroll,
    #[rust]
    last_width: f64,
    #[rust]
    prepared_time: Option<f64>,
    #[rust]
    show_actions: bool,
    #[rust]
    selection_source: Option<u64>,
    #[rust]
    selection_drag: TextSelectionController<usize>,
    /// Re-hit after the inner pane or PortalList paints its new position.
    #[rust]
    selection_rehit: Option<SelectionRehit>,
    #[rust(TextSelectionHandles::new(cx))]
    selection_handles: TextSelectionHandles,
    #[rust]
    touch_selection: bool,
    #[rust]
    handle_endpoint: Option<TextHandleEndpoint>,
    #[rust]
    bar_drag: Option<scrollbar::BarDrag>,
    #[rust]
    cache: RowCache,
}

/// An overview group stays pinned to its newest call until the reader
/// scrolls it (rows.rs overview_group reads `{key}:detached`).
fn detach_group(state: &mut RowState, key: &str) {
    if key.ends_with(":group:y") {
        state.expanded.insert(format!("{key}:detached"), true);
    }
}

/// Selection cannot cross a virtual row. Stop requesting frames as soon as
/// the corresponding edge of this row is visible, even in a longer stream.
pub(crate) fn row_scroll_delta(row: Rect, visible: Rect, delta: f64) -> f64 {
    let top = (row.pos.y - visible.pos.y).min(0.0);
    let bottom = (row.pos.y + row.size.y - visible.pos.y - visible.size.y).max(0.0);
    let delta = delta.clamp(top, bottom);
    if delta.abs() < 0.01 { 0.0 } else { delta }
}

/// The key painters compare `RowState.hover_hit` against.
pub fn hover_key(target: &HitTarget) -> String {
    match target {
        HitTarget::Copy { key, .. } | HitTarget::CopyResponse { key, .. } => key.clone(),
        HitTarget::Toggle(key) if key.starts_with("stamp:") => key.clone(),
        HitTarget::RewindMenu => "rewind".into(),
        HitTarget::Chrome(id) => id.clone(),
        // Inline captures can be megabytes; a hover state is not an image cache.
        HitTarget::Image { key } => key.read_id().unwrap_or("image").to_owned(),
        HitTarget::ScrollBar { key, .. } => scrollbar::hover_key(key),
        other => permission::hit_key(other),
    }
}

impl ChatRow {
    /// Prepare the snapshot used by both passes and obtain its exact height.
    /// No draw list, hit area, selection run or glyph batch is replaced here.
    pub fn measure(&mut self, cx: &mut Cx2d, width: f64) -> f64 {
        let Some(model) = self.model.as_ref() else {
            return 0.0;
        };
        if width.is_finite() && width > 0.0 {
            self.last_width = width;
        }
        let width = self.last_width.max(1.0);
        let epoch = crate::theme::epoch();
        let revision = model.state.borrow().revision;
        let dirty = cx.draw_event.draw_list_will_redraw(cx, self.draw_list.id());
        if let Some(height) = self.cache.height(width, epoch, revision, dirty) {
            return height;
        }
        let now = now_seconds();
        self.prepared_time = Some(now);
        let (kit_dry, canvas_dry) = (self.kit.dry, self.canvas.dry);
        self.kit.dry = true;
        self.canvas.dry = true;
        let mut state = model.state.borrow_mut();
        state.managed_preparation = true;
        state.preparing = true;
        let height = {
            let mut d = Draw {
                kit: &mut self.kit,
                canvas: &mut self.canvas,
                look: model.ctx.look,
                state: &mut state,
                now,
                area: self.area,
                owner: Some(self.draw_list.id()),
                animating: false,
                indicators: None,
            };
            let height = draw_row(cx, &mut d, &model.ctx, &model.item, 0.0, 0.0, width).0;
            self.cache.layout_pending = d.animating;
            height
        };
        let height = state.preparing_height(height, width, self.cache.layout_pending);
        state.preparing = false;
        self.kit.dry = kit_dry;
        self.canvas.dry = canvas_dry;
        self.cache.measurement = Some(Measurement {
            width,
            theme_epoch: epoch,
            revision,
            height,
        });
        self.cache.paint_dirty = true;
        height
    }

    /// The portal can keep its last widgets even if the next transcript is
    /// empty. Drop their snapshot and glyph runs without clearing the stable
    /// row's source-indexed selection.
    pub(super) fn release_model(&mut self, cx: &mut Cx) {
        let Some(old) = self.model.take() else {
            return;
        };
        self.close_form(cx);
        self.pressed = None;
        if self.answer_field.take().is_some() {
            self.answer.as_ptext_field().release_focus(cx);
            self.answer.set_text(cx, "");
        }
        if self.bar_drag.is_some() {
            old.state.borrow_mut().dragging_bar = None;
        }
        self.clear_selection(cx);
        self.canvas = Canvas::default();
        self.cache = RowCache::default();
        self.prepared_time = None;
    }

    pub fn set_model(&mut self, cx: &mut Cx, model: RowModel) {
        let same_owner = self.model.as_ref().is_some_and(|old| {
            old.panel == model.panel
                && old.item.id == model.item.id
                && Rc::ptr_eq(&old.state, &model.state)
                && old.ctx.host_id == model.ctx.host_id
                && old.ctx.agent_id == model.ctx.agent_id
        });
        if !same_owner {
            self.release_model(cx);
            self.selection_source = model.state.borrow().selection_source;
        }
        let same_item = same_owner
            && self
                .model
                .as_ref()
                .is_some_and(|old| old.item.same_content(&model.item));
        // A pending link doesn't claim a range until the mouse has moved.
        // Other drags can validate their source prefix after reflow.
        if same_owner
            && !same_item
            && self.selection_drag.is_active()
            && (self.pressed.is_some() || self.canvas.selection == Some((0, 0)))
        {
            self.clear_selection(cx);
        }
        // A refreshed select can reuse its row key. Never apply old filtered
        // indices, a captured press or a text edit to a different option list.
        if same_owner && !same_item && matches!(&model.item.kind, RowKind::Permission { .. }) {
            let mut state = model.state.borrow_mut();
            if state
                .permission
                .as_ref()
                .is_some_and(permission::CardState::is_select)
            {
                state.permission = None;
                self.pressed = None;
                self.answer.as_ptext_field().release_focus(cx);
                self.answer.set_text(cx, "");
                self.answer_field = None;
            }
        }
        let unchanged = same_item
            && self
                .model
                .as_ref()
                .is_some_and(|old| old.ctx.same_for(&model.ctx, &model.item));
        if !unchanged {
            self.cache.invalidate();
        }
        self.model = Some(model);
    }

    /// Moves the dragged inner region (`drag_key` along `drag_vertical`);
    /// returns true when its offset changed.
    fn pan(&mut self, cx: &mut Cx, delta: f64) -> bool {
        let Some(model) = &self.model else {
            return false;
        };
        let mut state = model.state.borrow_mut();
        let state = &mut *state;
        let (extents, offsets) = if self.drag_vertical {
            (&state.extent_y, &mut state.scroll_y)
        } else {
            (&state.extent_x, &mut state.scroll_x)
        };
        let max = extents.get(&self.drag_key).copied().unwrap_or(0.0);
        let mut position = offsets
            .get(&self.drag_key)
            .copied()
            .unwrap_or(0.0)
            .clamp(0.0, max);
        if !self.touch_scroll.apply_delta(&mut position, delta, max) {
            return false;
        }
        if let Some(offset) = offsets.get_mut(&self.drag_key) {
            *offset = position;
        } else {
            offsets.insert(self.drag_key.clone(), position);
        }
        if self.drag_vertical {
            detach_group(state, &self.drag_key);
        }
        self.area.redraw(cx);
        true
    }

    /// The deepest vertical region at `rel` that can still move by `delta`.
    fn vertical_target(&self, rel: DVec2, delta: f64) -> Option<String> {
        let model = self.model.as_ref()?;
        let state = model.state.borrow();
        self.canvas
            .scroll_regions_at(rel, true)
            .find(|key| {
                let max = state.extent_y.get(*key).copied().unwrap_or(0.0);
                let current = state
                    .scroll_y
                    .get(*key)
                    .copied()
                    .unwrap_or(0.0)
                    .clamp(0.0, max);
                if delta > 0.0 {
                    current < max - 0.01
                } else {
                    current > 0.01
                }
            })
            .map(str::to_owned)
    }

    /// A touch move while an inner region owns the drag: pans it and keeps
    /// the move from the list.
    fn drag_inner(&mut self, cx: &mut Cx, event: &Event, abs: DVec2, time: f64) {
        let point = if self.drag_vertical {
            abs
        } else {
            dvec2(abs.y, abs.x)
        };
        if let Some(delta) = self.touch_scroll.move_to(point, time) {
            self.pressed = None;
            if let Event::TouchUpdate(update) = event {
                for touch in &update.touches {
                    if matches!(touch.state, TouchState::Move) {
                        touch.handled.set(self.area);
                    }
                }
            }
            self.pan(cx, delta);
        }
    }

    fn rel(&self, cx: &Cx, abs: DVec2) -> DVec2 {
        let (shift, _) = cx.text_selection_viewport(
            self.area,
            self.canvas.origin,
            self.canvas.viewport.unwrap_or_default(),
        );
        abs - shift - self.canvas.origin
    }

    /// Places the form's web view over `field`, creating it for a new request. A web view
    /// that cannot be created leaves the card showing the form's questions.
    fn place_form(&mut self, cx: &mut Cx2d, field: Option<permission::FormField>) {
        let Some(field) = field else {
            self.close_form(cx);
            return;
        };
        let Some(model) = self.model.clone() else {
            return;
        };
        let RowKind::Permission { request, .. } = &model.item.kind else {
            return;
        };
        let id = request["id"].as_str().unwrap_or_default();
        if self.form.as_ref().is_some_and(|form| form.request != id) {
            self.close_form(cx);
        }
        if self.form.is_none() {
            let created = cx
                .get_current_window_id()
                .ok_or_else(|| "No window to place the form in".to_owned())
                .and_then(|window| {
                    let options = permission::form_options(request, field.theme.clone())
                        .ok_or_else(|| "The request has no form".to_owned())?;
                    WebView::new(cx, window, options)
                });
            match created {
                Ok(view) => {
                    self.form = Some(FormView {
                        request: id.to_owned(),
                        view,
                        theme: field.theme.clone(),
                        pump: Timer::empty(),
                        expiry: Timer::empty(),
                    });
                }
                Err(error) => {
                    log!("The form is shown as questions: {error}");
                    if let Some(card) = model.state.borrow_mut().permission.as_mut() {
                        card.form_unavailable = true;
                    }
                    self.area.redraw(cx);
                    return;
                }
            }
        }
        let dpi = cx.current_dpi_factor();
        let viewport = self.canvas.viewport;
        if let Some(form) = &mut self.form {
            if form.theme != field.theme {
                form.view.set_theme(&field.theme);
                form.theme = field.theme;
            }
            form.view.place(cx, field.rect, viewport, dpi);
            if form.pump.is_empty() {
                form.pump = cx.start_interval(0.016);
            }
            if !form.expiry.is_empty() {
                cx.stop_timer(std::mem::replace(&mut form.expiry, Timer::empty()));
            }
        }
    }

    fn close_form(&mut self, cx: &mut Cx) {
        if let Some(form) = self.form.take() {
            cx.stop_timer(form.pump);
            cx.stop_timer(form.expiry);
        }
    }

    /// Runs the web view and applies what the page reported. A row whose paint left the
    /// window (scrolled out, another page shown) hides the view and stops pumping it. A
    /// shown view keeps clear of the panel's controls over the stream: the bounds the
    /// panel publishes after drawing them, which follows this row's placement.
    fn pump_form(&mut self, cx: &mut Cx) {
        let attached = self.area.is_attached(cx);
        let bounds = self
            .model
            .as_ref()
            .and_then(|model| model.ctx.native_bounds.get());
        let Some(form) = self.form.as_mut() else {
            return;
        };
        if !attached {
            form.view.place(cx, Rect::default(), None, 1.0);
            cx.stop_timer(std::mem::replace(&mut form.pump, Timer::empty()));
            if form.expiry.is_empty() {
                form.expiry = cx.start_timeout(HIDDEN_FORM_LIFETIME);
            }
        } else {
            form.view.set_bounds(cx, bounds);
            if let Some(visible) = form.view.visible_rect() {
                let obscured = crate::common::overlay::floats_over(cx, self.area, visible);
                form.view.set_obscured(cx, obscured);
            }
        }
        let events = form.view.pump(cx);
        let Some(model) = self.model.clone() else {
            return;
        };
        let RowKind::Permission { key, .. } = &model.item.kind else {
            return;
        };
        for event in events {
            let mut state = model.state.borrow_mut();
            let Some(card) = state.permission.as_mut() else {
                continue;
            };
            match event {
                WebViewEvent::Height(height) => {
                    if card.form_height != Some(height) {
                        card.form_height = Some(height);
                        drop(state);
                        self.cache.invalidate();
                        self.area.redraw(cx);
                    }
                }
                WebViewEvent::Submitted(data) => {
                    if card.pending {
                        continue;
                    }
                    card.form_data = Some(data);
                    drop(state);
                    self.post(
                        cx,
                        RowEventKind::Answer {
                            key: key.clone(),
                            dismiss: false,
                        },
                    );
                }
                WebViewEvent::Invalid => {}
                WebViewEvent::Scroll { dy, .. } => {
                    drop(state);
                    self.post(cx, RowEventKind::Wheel { delta: dy });
                }
                WebViewEvent::Failed(error) => {
                    log!("The form is shown as questions: {error}");
                    card.form_unavailable = true;
                    drop(state);
                    self.close_form(cx);
                    self.cache.invalidate();
                    self.area.redraw(cx);
                    return;
                }
            }
        }
    }

    fn post(&self, cx: &mut Cx, kind: RowEventKind) {
        if let Some(model) = &self.model {
            cx.action(ChatRowEvent {
                panel: model.panel,
                row: model.item.id.clone(),
                kind,
            });
        }
    }

    /// Wheel over an inner scroll region that can still move in that
    /// direction: scrolls the deepest such region and reports true (the
    /// panel then keeps the event from the list).
    pub fn scroll_inner(&mut self, cx: &mut Cx, abs: DVec2, delta: DVec2) -> bool {
        if !self.area.clipped_rect(cx).contains(abs) {
            return false;
        }
        let rel = self.rel(cx, abs);
        self.scroll_region(cx, rel, delta)
    }

    fn scroll_region(&mut self, cx: &mut Cx, rel: DVec2, delta: DVec2) -> bool {
        let Some(model) = &self.model else {
            return false;
        };
        self.touch_scroll.reset();
        let mut state = model.state.borrow_mut();
        let state = &mut *state;
        let vertical = delta.x.abs() <= delta.y.abs();
        let amount = if vertical { delta.y } else { delta.x };
        for key in self.canvas.scroll_regions_at(rel, vertical) {
            let (extents, offsets) = if vertical {
                (&state.extent_y, &mut state.scroll_y)
            } else {
                (&state.extent_x, &mut state.scroll_x)
            };
            let max = extents.get(key).copied().unwrap_or(0.0);
            let current = offsets.get(key).copied().unwrap_or(0.0).clamp(0.0, max);
            let next = (current + amount).clamp(0.0, max);
            if (next - current).abs() > 0.01 {
                if let Some(offset) = offsets.get_mut(key) {
                    *offset = next;
                } else {
                    offsets.insert(key.to_owned(), next);
                }
                if vertical {
                    detach_group(state, key);
                }
                self.area.redraw(cx);
                return true;
            }
        }
        false
    }

    /// Row-local taps: expansion toggles, copy feedback, question form
    /// navigation. Returns false when the panel must handle the tap. A
    /// question card that switched questions asks to show its header.
    fn tap_local(&mut self, cx: &mut Cx, scope: &mut Scope, target: &HitTarget) -> bool {
        let active = |row: &Self| {
            row.model.as_ref().and_then(|m| {
                m.state
                    .borrow()
                    .permission
                    .as_ref()
                    .map(|c| c.active_question)
            })
        };
        let before = active(self);
        let handled = self.tap_row(cx, scope, target);
        if before.is_some() && active(self) != before {
            self.post(cx, RowEventKind::RevealTop);
        }
        if handled {
            self.area.redraw(cx);
        }
        handled
    }

    fn tap_row(&mut self, cx: &mut Cx, scope: &mut Scope, target: &HitTarget) -> bool {
        let Some(model) = self.model.clone() else {
            return true;
        };
        if super::mermaid::tap(&mut model.state.borrow_mut(), target) {
            self.area.redraw(cx);
            return true;
        }
        match target {
            HitTarget::Toggle(key) => {
                let mut state = model.state.borrow_mut();
                if key.starts_with("stamp:") {
                    // The elapsed label shows its end time while revealed.
                    state.copied.insert(key.clone(), Instant::now());
                } else {
                    state.toggle(key);
                }
                true
            }
            HitTarget::Copy { key, .. } | HitTarget::CopyResponse { key, .. } => {
                match target {
                    HitTarget::CopyResponse { response, .. } => {
                        cx.copy_html_to_clipboard(
                            &response.text,
                            &response.html(model.ctx.cwd.as_deref()),
                        );
                    }
                    HitTarget::Copy { text, .. } => cx.copy_to_clipboard(text),
                    _ => unreachable!(),
                }
                model
                    .state
                    .borrow_mut()
                    .copied
                    .insert(key.clone(), Instant::now());
                if let Some(ui) = scope.data.get_mut::<UiContext>() {
                    ui.effects.extend(
                        ui.tab_key
                            .clone()
                            .map(|tab_key| UiEffect::RedrawPane { tab_key }),
                    );
                }
                true
            }
            HitTarget::MarkdownTab { key, index } => {
                model.state.borrow_mut().select_markdown_tab(key, *index);
                true
            }
            HitTarget::QuestionTab { index, .. } => {
                if let Some(card) = model.state.borrow_mut().permission.as_mut() {
                    card.active_question = *index;
                }
                true
            }
            HitTarget::QuestionPage { forward, .. } => {
                if let Some(card) = model.state.borrow_mut().permission.as_mut() {
                    card.navigate_select(if *forward {
                        KeyCode::PageDown
                    } else {
                        KeyCode::PageUp
                    });
                }
                self.post(cx, RowEventKind::RevealTop);
                true
            }
            HitTarget::QuestionOption { index, .. } => {
                let RowKind::Permission { request, .. } = &model.item.kind else {
                    return true;
                };
                let Some(qs) = permission::questions(request) else {
                    return true;
                };
                let mut state = model.state.borrow_mut();
                if let Some(card) = state.permission.as_mut() {
                    let active = card.active_question.min(qs.len().saturating_sub(1));
                    if let Some(q) = qs.get(active)
                        && card.toggle(q, active, *index, qs.len())
                    {
                        // The custom answer was replaced by the option.
                        self.answer.set_text(cx, "");
                    }
                }
                true
            }
            HitTarget::QuestionPrimary { key } => {
                // A form shown as HTML submits from its page: the data arrives as an event.
                if let Some(form) = self.form.as_mut() {
                    let pending = model
                        .state
                        .borrow()
                        .permission
                        .as_ref()
                        .is_some_and(|card| card.pending);
                    if !pending {
                        form.view.submit();
                    }
                    return true;
                }
                let RowKind::Permission { request, .. } = &model.item.kind else {
                    return true;
                };
                let Some(qs) = permission::questions(request) else {
                    return true;
                };
                let mut state = model.state.borrow_mut();
                let Some(card) = state.permission.as_mut() else {
                    return true;
                };
                if card.pending {
                    return true;
                }
                let index = card.active_question.min(qs.len().saturating_sub(1));
                let last = index + 1 >= qs.len();
                if !last {
                    if card.is_answered(&qs[index], index) {
                        card.active_question = index + 1;
                    }
                    return true;
                }
                if !qs.iter().enumerate().all(|(i, q)| card.is_answered(q, i)) {
                    return true;
                }
                drop(state);
                self.post(
                    cx,
                    RowEventKind::Answer {
                        key: key.clone(),
                        dismiss: false,
                    },
                );
                true
            }
            HitTarget::QuestionDismiss { key } => {
                if model
                    .state
                    .borrow()
                    .permission
                    .as_ref()
                    .is_some_and(|c| c.pending)
                {
                    return true;
                }
                self.post(
                    cx,
                    RowEventKind::Answer {
                        key: key.clone(),
                        dismiss: true,
                    },
                );
                true
            }
            HitTarget::ScrollX(_) | HitTarget::ScrollY(_) | HitTarget::ScrollBar { .. } => true,
            _ => false,
        }
    }

    fn context_menu(&self, cx: &mut Cx, at: DVec2, link: Option<HitTarget>) {
        let selection = if link.is_none()
            && let Some((a, b)) = self.canvas.selected_range()
            && self
                .canvas
                .offset_at(self.rel(cx, at))
                .is_some_and(|i| (a..=b).contains(&i))
        {
            CopiedSelection::capture(&self.canvas)
        } else {
            None
        };
        self.post(
            cx,
            RowEventKind::ContextMenu {
                at,
                link,
                selection,
            },
        );
    }

    fn set_hover(&mut self, cx: &mut Cx, rel: Option<DVec2>) {
        let Some(model) = &self.model else { return };
        let (hit, link) = match rel {
            Some(rel) => match self.canvas.hit_at(rel) {
                Some(HitTarget::Link { href, .. }) => (None, Some(href.clone())),
                Some(target) => (Some(hover_key(target)), None),
                None => (None, None),
            },
            None => (None, None),
        };
        let hovered = rel.is_some();
        let mut state = model.state.borrow_mut();
        let cursor_hand = hit.is_some() || link.is_some();
        if state.hover_hit != hit || state.hover_link != link || state.hovered != hovered {
            state.hover_hit = hit;
            state.hover_link = link;
            state.hovered = hovered;
            drop(state);
            self.area.redraw(cx);
        }
        if hovered {
            cx.set_cursor(if cursor_hand {
                MouseCursor::Hand
            } else {
                MouseCursor::Text
            });
        }
    }

    fn clear_selection(&mut self, cx: &mut Cx) {
        self.selection_drag.finish(cx);
        self.selection_rehit = None;
        self.touch_uid = None;
        self.selection_handles.cancel(cx);
        self.touch_selection = false;
        self.handle_endpoint = None;
        cx.clear_text_selection(self.area);
        self.show_actions = false;
        self.touch_scroll.reset();
        self.drag = Drag::None;
        if self.bar_drag.take().is_some()
            && let Some(model) = &self.model
        {
            model.state.borrow_mut().dragging_bar = None;
        }
        self.pressed = None;
        self.set_selection(cx, None);
    }

    fn record_selection(&mut self, selection: Option<(usize, usize)>) {
        self.canvas.selection = selection;
        let source = self.canvas.selection_source_hash();
        if let Some(model) = &self.model {
            let mut state = model.state.borrow_mut();
            state.selection = selection;
            state.selection_source = source;
        }
        self.selection_source = source;
    }

    fn set_selection(&mut self, cx: &mut Cx, selection: Option<(usize, usize)>) {
        self.record_selection(selection);
        if selection.is_some() {
            cx.claim_text_selection(self.area);
        } else {
            cx.clear_text_selection(self.area);
        }
        self.area.redraw(cx);
    }

    fn begin_selection(
        &mut self,
        cx: &mut Cx,
        abs: DVec2,
        touch: bool,
        unit: TextSelectionUnit,
        shift: bool,
    ) {
        let Some(offset) = self.canvas.offset_at(self.rel(cx, abs)) else {
            if self.pressed.is_none() {
                self.clear_selection(cx);
            }
            return;
        };
        let mut range = self.canvas.selection_span(unit, offset);
        if shift
            && unit == TextSelectionUnit::Character
            && let Some((anchor, _)) = self.canvas.selection
        {
            range.0 = anchor;
        }
        self.drag = Drag::None;
        self.selection_drag.begin(abs, touch, unit, range);
        // A simple link click still belongs to the link. Keep the source hit
        // from mouse-down, but don't claim focus until it becomes a text drag.
        if self.pressed.is_some() && unit == TextSelectionUnit::Character && !shift {
            return;
        }
        self.pressed = None;
        self.touch_selection = touch;
        self.show_actions = touch && range.0 != range.1;
        self.set_selection(cx, Some(range));
    }

    fn range_at(&self, rel: DVec2) -> Option<(usize, usize)> {
        if let Some(endpoint) = self.handle_endpoint {
            let hit = self.canvas.offset_at_handle(rel)?;
            return Some(TextSelectionController::handle_range(
                self.canvas.selection?,
                endpoint,
                hit,
            ));
        }
        let hit = self.canvas.offset_at(rel)?;
        self.selection_drag
            .extend(hit, |unit| self.canvas.selection_span(unit, hit))
    }

    fn extend_selection(&mut self, cx: &mut Cx, point: DVec2) {
        self.selection_rehit = None;
        if let Some(range) = self.range_at(point - self.canvas.origin)
            && self.canvas.selection != Some(range)
        {
            self.set_selection(cx, Some(range));
        }
    }

    fn selection_geometry(&self, cx: &Cx) -> (DVec2, Rect) {
        let viewport = self.canvas.selection_viewport(
            self.canvas.viewport.unwrap_or_default(),
            self.handle_endpoint,
        );
        cx.text_selection_viewport(self.area, self.canvas.origin, viewport)
    }

    fn post_selection_scroll(&self, cx: &mut Cx, delta: f64) {
        if let Some(model) = &self.model {
            self.post(
                cx,
                RowEventKind::SelectionScroll {
                    index: model.index,
                    delta,
                },
            );
        }
    }

    fn scroll_selection(&mut self, cx: &mut Cx, point: DVec2, delta: DVec2) {
        if delta == DVec2::default() {
            return;
        }
        let rel = point - self.canvas.origin;
        let horizontal = delta.x != 0.0 && self.canvas.scroll_region_at(rel, false).is_some();
        let vertical = delta.y != 0.0 && self.canvas.scroll_region_at(rel, true).is_some();
        // A capped detail owns its edge even at its limit. Don't also scroll
        // the transcript on diagonal movement over a horizontal code pane.
        let mut timeline_y = None;
        let moved = if horizontal || vertical {
            let x = horizontal && self.scroll_region(cx, rel, dvec2(delta.x, 0.0));
            let y = vertical && self.scroll_region(cx, rel, dvec2(0.0, delta.y));
            x || y
        } else {
            let (shift, owner) = cx.text_selection_viewport(
                self.area,
                self.canvas.origin,
                self.canvas.viewport.unwrap_or_default(),
            );
            let row = Rect {
                pos: self.canvas.origin + shift,
                size: self.area.rect(cx).size,
            };
            let delta = row_scroll_delta(row, owner, delta.y);
            if delta != 0.0 {
                timeline_y = Some(self.canvas.origin.y);
                self.post_selection_scroll(cx, delta);
            }
            delta != 0.0
        };
        if moved {
            self.selection_rehit = Some(SelectionRehit { point, timeline_y });
        } else {
            self.selection_drag.stop_scroll();
        }
    }

    fn selection_frame(&mut self, cx: &mut Cx, event: &Event) {
        if !self.selection_drag.is_active() || !matches!(event, Event::NextFrame(_)) {
            return;
        }
        let (shift, viewport) = self.selection_geometry(cx);
        if viewport.size.x <= 0.0
            || viewport.size.y <= 0.0
            || !cx.fingers.is_area_captured(self.area)
            || !self.area.is_attached(cx)
        {
            self.clear_selection(cx);
            return;
        }
        if let Some((point, delta)) = self.selection_drag.frame(cx, event, viewport) {
            if self.selection_rehit.is_some() {
                // No new geometry since the previous request.
                self.selection_drag.stop_scroll();
                return;
            }
            self.extend_selection(cx, point - shift);
            self.scroll_selection(cx, point - shift, delta);
        }
    }

    fn handle_selection_event(&mut self, cx: &mut Cx, event: &Event) -> bool {
        let Some(action) = self.selection_handles.handle_event(cx, event, self.area) else {
            return false;
        };
        self.touch_scroll.reset();
        self.selection_drag.finish(cx);
        self.selection_rehit = None;
        self.show_actions = false;
        self.drag = Drag::None;
        self.pressed = None;
        self.touch_uid = None;
        self.handle_endpoint = Some(action.endpoint);
        if action.phase == TextHandlePhase::Start {
            self.post_selection_scroll(cx, 0.0);
        }
        if action.phase != TextHandlePhase::Cancel {
            let (shift, viewport) = self.selection_geometry(cx);
            let point = dvec2(
                action
                    .abs
                    .x
                    .clamp(viewport.pos.x, viewport.pos.x + viewport.size.x.max(0.0)),
                action
                    .abs
                    .y
                    .clamp(viewport.pos.y, viewport.pos.y + viewport.size.y.max(0.0)),
            ) - shift;
            self.extend_selection(cx, point);
            self.scroll_selection(cx, point, action.scroll);
        }
        if matches!(action.phase, TextHandlePhase::End | TextHandlePhase::Cancel) {
            self.handle_endpoint = None;
            self.show_actions =
                action.phase == TextHandlePhase::End && self.canvas.selected_range().is_some();
        }
        self.area.redraw(cx);
        true
    }
}

impl Widget for ChatRow {
    fn area_events_only(&self) -> bool {
        // Forms blur on outside presses and have their own timers; the answer
        // field owns a nested focus/capture area. A recycled slot can also
        // inherit hover from the stable message state rather than its widget.
        self.form.is_none()
            && self.answer_field.is_none()
            && self.pressed.is_none()
            && self.touch_uid.is_none()
            && self.bar_drag.is_none()
            && !self.touch_scroll.is_flinging()
            && !self.selection_drag.is_active()
            && !self.selection_handles.is_dragging()
            && !self
                .model
                .as_ref()
                .is_some_and(|m| m.state.borrow().hovered)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if let Some(form) = &mut self.form {
            match event {
                Event::Timer(timer) if form.expiry.is_timer(timer).is_some() => {
                    self.close_form(cx);
                }
                Event::Timer(timer) if form.pump.is_timer(timer).is_some() => self.pump_form(cx),
                #[cfg(any(target_os = "android", target_os = "ios"))]
                Event::Pause | Event::Background if !form.pump.is_empty() => {
                    cx.stop_timer(std::mem::take(&mut form.pump));
                }
                #[cfg(any(target_os = "android", target_os = "ios"))]
                Event::Foreground | Event::Resume
                    if form.pump.is_empty() && form.expiry.is_empty() =>
                {
                    form.pump = cx.start_interval(0.016);
                }
                Event::Signal => self.pump_form(cx),
                // A press on the app's own surface takes the keyboard back from the page.
                Event::MouseDown(_) | Event::TouchUpdate(_) => form.view.blur(),
                _ => {}
            }
        }
        if self.handle_selection_event(cx, event) {
            return;
        }
        if !self.area.is_valid(cx)
            || matches!(
                event,
                Event::AppLostFocus | Event::Pause | Event::Background | Event::Shutdown
            )
            || matches!(event, Event::TouchUpdate(update) if update.cancelled)
        {
            if self.selection_drag.is_active() || self.bar_drag.is_some() {
                self.clear_selection(cx);
            }
            self.pressed = None;
            self.touch_uid = None;
            self.drag = Drag::None;
            self.touch_scroll.reset();
        }
        self.selection_frame(cx, event);
        if let Some(delta) = self.touch_scroll.frame(cx, event) {
            self.pan(cx, delta);
        }
        // The answer or local option filter owns these keys only while its
        // native editor has focus. Other visible cards must not react.
        if self.answer_field.is_some() {
            if let Event::KeyDown(key) = event
                && key.modifiers == KeyModifiers::default()
                && matches!(
                    key.key_code,
                    KeyCode::ArrowUp | KeyCode::ArrowDown | KeyCode::PageUp | KeyCode::PageDown
                )
                && cx.has_key_focus(self.answer.widget(id!(input)).area())
                && let Some(model) = &self.model
                && let Some(card) = model.state.borrow_mut().permission.as_mut()
                && card.is_select()
            {
                card.navigate_select(key.key_code);
                self.area.redraw(cx);
                return;
            }
            self.answer.handle_event(cx, event, scope);
            if let Event::Actions(actions) = event {
                if let Some(text) = self.answer.as_ptext_field().changed(actions)
                    && let Some(model) = self.model.clone()
                {
                    if let RowKind::Permission { request, .. } = &model.item.kind
                        && let Some(qs) = permission::questions(request)
                    {
                        let mut state = model.state.borrow_mut();
                        if let Some(card) = state.permission.as_mut() {
                            let active = card.active_question.min(qs.len().saturating_sub(1));
                            card.set_other(&qs[active], active, &text);
                        }
                    }
                    self.area.redraw(cx);
                }
                let field = self.answer.as_ptext_field();
                if field.returned(actions).is_some()
                    && let Some(model) = &self.model
                    && let RowKind::Permission { key, request } = &model.item.kind
                    && !permission::is_elicitation(request)
                {
                    let accepted = model
                        .state
                        .borrow_mut()
                        .permission
                        .as_mut()
                        .is_some_and(permission::CardState::accept_field);
                    if accepted {
                        let target = HitTarget::QuestionPrimary { key: key.clone() };
                        self.tap_local(cx, scope, &target);
                    }
                } else if field.escaped(actions)
                    && let Some(model) = &self.model
                    && let RowKind::Permission { key, request } = &model.item.kind
                    && request["metadata"]["ompExtensionUi"] == true
                    && matches!(
                        request["metadata"]["extensionUiMethod"].as_str(),
                        Some("select" | "input")
                    )
                {
                    let target = HitTarget::QuestionDismiss { key: key.clone() };
                    self.tap_local(cx, scope, &target);
                }
            }
        }
        // Final-position rows retain their full area for selection geometry.
        // Only the visible stream may start a gesture, not fixed chrome above it.
        let viewport = match event {
            Event::MouseDown(_)
            | Event::MouseMove(_)
            | Event::MouseUp(_)
            | Event::MouseLeave(_)
            | Event::TouchUpdate(_)
            | Event::LongPress(_)
            | Event::Scroll(_) => self.canvas.viewport.map(|viewport| {
                cx.text_selection_viewport(self.area, self.canvas.origin, viewport)
                    .1
            }),
            _ => self.canvas.viewport,
        };
        match event.hits_with_test(cx, self.area, |abs, rect, margin| {
            viewport.is_some_and(|viewport| viewport.contains(abs))
                && Margin::rect_contains_with_margin(abs, rect, margin)
        }) {
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => {
                let rel = self.rel(cx, e.abs);
                self.set_hover(cx, Some(rel));
            }
            Hit::FingerHoverOut(_) => self.set_hover(cx, None),
            Hit::FingerDown(e) => {
                if self.touch_uid.is_some() || self.selection_drag.is_active() {
                    return;
                }
                self.touch_uid = e.device.touch_uid();
                self.touch_scroll.reset();
                let rel = self.rel(cx, e.abs);
                self.drag = Drag::None;
                self.pressed = None;
                let region = self.canvas.hit_region_at(rel);
                if !e.device.is_primary_hit() {
                    if e.mouse_button().is_some_and(|b| b.is_secondary()) {
                        match region {
                            Some((_, link)) if link.is_link() => {
                                self.context_menu(cx, e.abs, Some(link.clone()))
                            }
                            None if !self.canvas.runs.is_empty() => {
                                self.context_menu(cx, e.abs, None)
                            }
                            _ => {}
                        }
                    }
                    return;
                }
                if let Some((rect, target)) = region {
                    // A scroll bar: grab its thumb (or page its track) and drag it.
                    if let Some(model) = self.model.clone() {
                        let mut state = model.state.borrow_mut();
                        if let Some(drag) = scrollbar::BarDrag::press(target, rel, &mut state) {
                            if drag.vertical {
                                detach_group(&mut state, &drag.key);
                            }
                            self.bar_drag = Some(drag);
                            self.drag = Drag::Bar;
                            self.area.redraw(cx);
                            return;
                        }
                    }
                    self.pressed = Some((target.clone(), rect.translate(e.abs - rel)));
                    if !target.is_link() {
                        return;
                    }
                }
                if e.device.is_touch() {
                    // An inner region takes the drag only along an axis it can
                    // scroll; otherwise the list keeps the gesture.
                    if self.canvas.scroll_region_at(rel, false).is_some()
                        || self.canvas.scroll_region_at(rel, true).is_some()
                    {
                        self.drag = Drag::Pending;
                        self.drag_start = (e.abs, e.time);
                    }
                    return;
                }
                self.begin_selection(
                    cx,
                    e.abs,
                    false,
                    TextSelectionUnit::from_taps(e.tap_count),
                    e.modifiers.shift,
                );
            }
            Hit::FingerLongPress(e) => {
                let Some(uid) = self.touch_uid else { return };
                if e.device.touch_uid() != Some(uid)
                    || self.selection_drag.is_active()
                    || !matches!(self.drag, Drag::None | Drag::Pending)
                    || !viewport.is_some_and(|r| r.contains(e.abs))
                {
                    return;
                }
                self.touch_scroll.reset();
                if let Some((target, _)) = self.pressed.take() {
                    if target.is_link() && self.canvas.hit_at(self.rel(cx, e.abs)) == Some(&target)
                    {
                        self.clear_selection(cx);
                        self.context_menu(cx, e.abs, Some(target));
                    }
                    return;
                }
                self.begin_selection(cx, e.abs, true, TextSelectionUnit::Word, false);
            }
            Hit::FingerMove(e) if e.device.touch_uid() != self.touch_uid => {}
            Hit::FingerMove(e) if self.selection_drag.is_active() => {
                if let (Some(uid), Event::TouchUpdate(update)) = (self.touch_uid, event)
                    && let Some(touch) = update.touches.iter().find(|touch| touch.uid == uid)
                {
                    // Consume even sub-slop moves: the held word owns the touch.
                    touch.handled.set(self.area);
                }
                if self.pressed.is_some() {
                    if e.move_distance() < TAP_COUNT_DISTANCE {
                        return;
                    }
                    self.pressed = None;
                    self.touch_selection = false;
                }
                let (shift, viewport) = self.selection_geometry(cx);
                if let Some(point) = self.selection_drag.pointer(cx, e.abs, viewport) {
                    self.show_actions = false;
                    self.extend_selection(cx, point - shift);
                }
            }
            Hit::FingerMove(e) => match self.drag {
                Drag::Pending => {
                    let (start, time) = self.drag_start;
                    let moved = e.abs - start;
                    if moved.x.abs().max(moved.y.abs()) >= TAP_COUNT_DISTANCE {
                        self.drag = Drag::None;
                        let rel = self.rel(cx, start);
                        let target = if moved.x.abs() > moved.y.abs() {
                            self.canvas
                                .scroll_region_at(rel, false)
                                .map(|key| (key.to_owned(), false))
                        } else {
                            self.vertical_target(rel, -moved.y).map(|key| (key, true))
                        };
                        if let Some((key, vertical)) = target {
                            self.drag = if vertical {
                                Drag::ScrollY
                            } else {
                                Drag::ScrollX
                            };
                            self.drag_key = key;
                            self.drag_vertical = vertical;
                            self.touch_scroll.begin(
                                if vertical {
                                    start
                                } else {
                                    dvec2(start.y, start.x)
                                },
                                time,
                                true,
                            );
                            self.drag_inner(cx, event, e.abs, e.time);
                        }
                    }
                }
                Drag::ScrollX | Drag::ScrollY => self.drag_inner(cx, event, e.abs, e.time),
                Drag::Bar => {
                    if let (DigitDevice::Touch { uid }, Event::TouchUpdate(update)) =
                        (e.device, event)
                        && let Some(touch) = update.touches.iter().find(|touch| touch.uid == uid)
                    {
                        touch.handled.set(self.area);
                    }
                    let rel = self.rel(cx, e.abs);
                    if let (Some(drag), Some(model)) = (&self.bar_drag, &self.model)
                        && drag.drag_to(rel, &mut model.state.borrow_mut())
                    {
                        self.area.redraw(cx);
                    }
                }
                Drag::None => {
                    if self.pressed.as_ref().is_some_and(|(t, _)| t.is_link())
                        && e.move_distance() >= TAP_COUNT_DISTANCE
                    {
                        self.pressed = None;
                    }
                }
            },
            Hit::FingerUp(e) if e.device.touch_uid() == self.touch_uid => {
                let selected_touch = self.selection_drag.is_touch();
                self.selection_drag.finish(cx);
                self.selection_rehit = None;
                self.touch_uid = None;
                self.touch_scroll.release(e.time);
                self.touch_scroll.schedule(cx);
                if let Some((target, rect)) = self.pressed.take() {
                    let rel = self.rel(cx, e.abs);
                    if e.is_over
                        && e.device.is_primary_hit()
                        && (!target.is_link()
                            || (e.abs - e.abs_start).length() < TAP_COUNT_DISTANCE)
                        && !e.has_long_press_occurred
                        && (!e.device.is_touch() || e.was_tap())
                        && self.canvas.hit_at(rel) == Some(&target)
                    {
                        self.clear_selection(cx);
                        if !self.tap_local(cx, scope, &target) {
                            let intent =
                                FileLinkIntent::from_pointer(e.modifiers, e.device.is_touch());
                            self.post(
                                cx,
                                RowEventKind::Tap {
                                    target,
                                    rect,
                                    intent,
                                },
                            );
                        }
                    }
                    self.area.redraw(cx);
                } else if selected_touch {
                    self.show_actions = self.canvas.selected_range().is_some();
                    self.area.redraw(cx);
                } else if e.device.is_touch() && e.was_tap() {
                    // Long press and handle drags belong to native selection.
                    // A separate tap on the highlight opens the message actions.
                    let point = self.canvas.origin + self.rel(cx, e.abs);
                    if e.is_over
                        && self.touch_selection
                        && self.model.as_ref().is_some_and(|m| {
                            !m.ctx.is_subagent
                                && m.ctx.capabilities["supportsSideQuestions"] == true
                        })
                        && self
                            .canvas
                            .selection_rects()
                            .iter()
                            .any(|r| r.contains(point))
                    {
                        self.context_menu(cx, e.abs, None);
                    }
                    self.clear_selection(cx);
                }
                if self.bar_drag.take().is_some() {
                    if let Some(model) = &self.model {
                        model.state.borrow_mut().dragging_bar = None;
                    }
                    self.area.redraw(cx);
                }
                self.drag = Drag::None;
            }
            Hit::FingerScroll(_) => self.touch_scroll.reset(),
            Hit::TextCopy(ce) | Hit::TextCut(ce) => {
                self.canvas.copy_selection(&ce);
            }
            Hit::KeyDown(ke)
                if ke.key_code == KeyCode::KeyA && TextInteraction::shortcut(ke.modifiers) =>
            {
                self.set_selection(cx, Some((0, self.canvas.source_len())));
            }
            Hit::KeyFocusLost(_) => self.clear_selection(cx),
            // A click, recycled area or another pointer owner can replace
            // Makepad's previous hover area before it emits HoverOut.
            _ if matches!(event, Event::MouseMove(_) | Event::MouseLeave(_)) => {
                self.set_hover(cx, None);
            }
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let Some(model) = self.model.as_ref() else {
            return DrawStep::done();
        };
        // Glyph culling, hit geometry and native input anchors depend on the final
        // rect and viewport. Repaint on movement rather than translating stale clips.
        let dirty = cx.will_redraw(&mut self.draw_list, walk);
        let repaint = dirty
            || self.cache.paint_dirty
            || self.cache.viewport != self.canvas.viewport
            || self.selection_drag.is_active()
            || self.touch_selection
            || self.answer_field.is_some()
            || self.form.is_some()
            || cx.text_actions_active(self.area);
        let compose = repaint || cx.will_redraw(&mut self.composition, walk);
        if self.composition.begin_maybe(cx, compose).is_err() {
            cx.walk_turtle(walk);
            return DrawStep::done();
        }
        if self.draw_list.begin_maybe(cx, repaint).is_err() {
            cx.walk_turtle(walk);
            self.indicators.draw(cx, &mut self.kit);
            self.composition.end(cx);
            return DrawStep::done();
        }
        self.indicators.begin();
        let model = model.clone();
        cx.begin_turtle(walk, Layout::default());
        let origin = cx.turtle().pos();
        let width = cx.turtle().rect().size.x;
        if width.is_finite() && width > 0.0 {
            self.last_width = width;
        }
        let width = self.last_width.max(1.0);
        self.kit.begin_layer(cx);
        let selection_color = with_alpha(model.ctx.look.palette.accent, 0.3);
        let selection = model.state.borrow().selection;
        self.canvas.begin(origin);
        self.canvas.selection = selection;
        let now = self.prepared_time.take().unwrap_or_else(now_seconds);
        let (height, field, animating) = {
            let mut state = model.state.borrow_mut();
            state.find_y = None;
            let mut d = Draw {
                kit: &mut self.kit,
                canvas: &mut self.canvas,
                look: model.ctx.look,
                state: &mut state,
                now,
                area: self.area,
                owner: Some(self.draw_list.id()),
                animating: false,
                indicators: Some(&mut self.indicators),
            };
            let (h, field) = draw_row(
                cx,
                &mut d,
                &model.ctx,
                &model.item,
                origin.x,
                origin.y,
                width,
            );
            let animating = d.animating;
            let h = if state.presentation_restoring && state.measured_width == width {
                state.height.max(h)
            } else {
                h
            };
            state.height = h;
            if let Some(y) = state.find_y {
                state.find_y = Some(y - origin.y);
            }
            (h, field, animating)
        };
        if !model.state.borrow().presentation_restoring
            && (self.selection_source != self.canvas.selection_source_hash()
                || (self.selection_drag.is_active() && self.canvas.runs.is_empty()))
        {
            self.clear_selection(cx);
        }
        if let Some(rehit) = self.selection_rehit.take() {
            if rehit.timeline_y == Some(origin.y) {
                self.selection_drag.stop_scroll();
            }
            if let Some(range) = self.range_at(rehit.point - origin)
                && self.canvas.selection != Some(range)
            {
                self.record_selection(Some(range));
            }
        }
        // Selection from this frame's runs. Appended after the text, it still
        // joins this row's box batch, which `begin_layer` opened before any
        // text batch, so it renders beneath the glyphs.
        let selection_rects = self.canvas.selection_rects();
        let selection_area = if selection_rects.is_empty() {
            Area::Empty
        } else {
            self.kit.rect.begin_many_instances(cx);
            for &r in &selection_rects {
                self.kit.rect(cx, r, selection_color, 2.0);
            }
            self.kit.rect.end_many_instances(cx);
            self.kit.rect.area()
        };
        let (field, form) = match field {
            Some(permission::CardField::Answer(field)) => (Some(field), None),
            Some(permission::CardField::Form(form)) => (None, Some(form)),
            None => (None, None),
        };
        if let Some(field) = &field {
            let text = self.answer.text();
            if text != field.text {
                self.answer.set_text(cx, &field.text);
            }
            self.answer
                .as_ptext_field()
                .set_placeholder(cx, &field.placeholder);
            self.answer
                .as_ptext_field()
                .set_read_only(cx, !field.enabled);
            let inner = Rect {
                pos: field.rect.pos + dvec2(1.0, 1.0),
                size: field.rect.size - dvec2(2.0, 2.0),
            };
            let _ = self.answer.draw_walk(
                cx,
                scope,
                Walk {
                    abs_pos: Some(inner.pos),
                    margin: Margin::default(),
                    width: Size::Fixed(inner.size.x),
                    height: Size::Fixed(inner.size.y),
                },
            );
        }
        self.answer_field = field;
        self.place_form(cx, form);
        cx.walk_turtle(Walk {
            abs_pos: None,
            margin: Margin::default(),
            width: Size::Fill,
            height: Size::Fixed(height),
        });
        cx.end_turtle_with_area(&mut self.area);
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
            let viewport = self.canvas.selection_viewport(
                self.canvas.viewport.unwrap_or(Rect {
                    pos: origin,
                    size: dvec2(width, height),
                }),
                self.handle_endpoint,
            );
            self.selection_handles
                .draw(cx, self.area, viewport, a, b, anchor == cursor, false);
        }
        self.draw_list.end(cx);
        self.indicators.draw(cx, &mut self.kit);
        self.composition.end(cx);
        if !self.selection_handles.is_dragging()
            && (self.show_actions || cx.text_actions_active(self.area))
        {
            self.show_actions = false;
            cx.show_text_actions_for_area(
                self.area,
                selection_area,
                TextActionCapabilities {
                    copy: true,
                    select_all: true,
                    ..Default::default()
                },
            );
        }
        self.cache.paint_dirty = false;
        self.cache.viewport = self.canvas.viewport;
        if self.cache.layout_pending || animating {
            let area = self.area;
            crate::common::clock::register_every(cx, area, crate::common::clock::MOTION_PERIOD);
        }
        DrawStep::done()
    }
}

impl ChatRowRef {
    pub fn set_model(&self, cx: &mut Cx, model: RowModel) {
        if let Some(mut row) = self.borrow_mut() {
            row.set_model(cx, model);
        }
    }

    pub fn measure(&self, cx: &mut Cx2d, width: f64) -> f64 {
        self.borrow_mut()
            .map_or(0.0, |mut row| row.measure(cx, width))
    }

    /// Paint only after PortalList resolves this frame's exact row positions.
    pub fn paint_final(&self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk, viewport: Rect) {
        if let Some(mut row) = self.borrow_mut() {
            row.kit.viewport = Some(viewport);
            row.canvas.viewport = Some(viewport);
            let _ = row.draw_walk(cx, scope, walk);
        }
    }

    pub(super) fn read_peek(&self) -> Option<super::details::ReadPeek> {
        let row = self.borrow()?;
        let state = row.model.as_ref()?.state.borrow();
        super::details::ReadPeek::hovered(&row.canvas, state.hover_hit.as_deref())
    }

    pub fn scroll_inner(&self, cx: &mut Cx, abs: DVec2, delta: DVec2) -> bool {
        self.borrow_mut()
            .is_some_and(|mut row| row.scroll_inner(cx, abs, delta))
    }

    /// The current find match's y inside this row, after its last draw.
    pub fn find_y(&self) -> Option<f64> {
        self.borrow()
            .and_then(|row| row.model.as_ref().and_then(|m| m.state.borrow().find_y))
    }

    pub fn rect(&self, cx: &Cx) -> Rect {
        self.borrow()
            .map(|row| row.area.rect(cx))
            .unwrap_or_default()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn text_point(&self, offset: usize) -> Option<DVec2> {
        Some(self.borrow()?.canvas.caret_rect(offset, true)?.center())
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn image_point(&self, cx: &Cx, index: usize) -> Option<DVec2> {
        let row = self.borrow()?;
        row.canvas.hits.iter().find_map(|(rect, hit)| {
            (*hit == HitTarget::UserImage { index }).then(|| row.area.rect(cx).pos + rect.center())
        })
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn link_point(&self, cx: &Cx, url: &str) -> Option<DVec2> {
        let row = self.borrow()?;
        row.canvas.hits.iter().find_map(|(rect, hit)| {
            matches!(hit, HitTarget::Link { href, .. } if &**href == url)
                .then(|| row.area.rect(cx).pos + rect.center())
        })
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn selection_scroll_stops_when_the_row_edge_is_visible() {
        let row = rect_xywh(0.0, 10.0, 400.0, 120.0);
        let visible = rect_xywh(0.0, 17.0, 400.0, 100.0);
        assert_eq!(row_scroll_delta(row, visible, -20.0), -7.0);
        assert_eq!(row_scroll_delta(row, visible, 20.0), 13.0);
        assert_eq!(row_scroll_delta(row, visible, 4.0), 4.0);
        assert_eq!(row_scroll_delta(row, row, -20.0), 0.0);
        assert_eq!(row_scroll_delta(row, row, 20.0), 0.0);
    }

    fn settled() -> RowCache {
        RowCache {
            measurement: Some(Measurement {
                width: 640.0,
                theme_epoch: 3,
                revision: 7,
                height: 112.0,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn cached_height_rejects_reflow_state_and_async_invalidations() {
        let cache = settled();
        assert_eq!(cache.height(640.0, 3, 7, false), Some(112.0));
        assert_eq!(cache.height(320.0, 3, 7, false), None);
        assert_eq!(cache.height(640.0, 4, 7, false), None);
        assert_eq!(cache.height(640.0, 3, 8, false), None);
        // A matching source is insufficient when an image, font layout or
        // highlight completed, or an interactive child requested a redraw.
        assert_eq!(cache.height(640.0, 3, 7, true), None);
    }

    #[test]
    fn pending_measurement_is_retried_on_scroll_without_a_child_redraw() {
        let mut cache = settled();
        // A row measured while entering/leaving the viewport can have a
        // worker result even when scrolling only invalidates the parent.
        cache.layout_pending = true;
        assert_eq!(cache.height(640.0, 3, 7, false), None);
        cache.layout_pending = false;
        assert_eq!(cache.height(640.0, 3, 7, false), Some(112.0));
    }

    #[test]
    fn indicator_clock_paint_keeps_cached_row_height() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        makepad_draw::live_design(&mut cx);
        makepad_draw::shader::draw_trapezoid::DrawTrapezoidVector::register_main_module(&mut cx);
        cx.live_expand();
        let pass = Pass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(640.0, 112.0));
        let mut row = DrawList2d::new(&mut cx);
        let mut body = DrawList2d::new(&mut cx);
        let mut indicator = DrawList2d::new(&mut cx);
        {
            let initial = DrawEvent::default();
            let mut draw = makepad_widgets::makepad_draw::CxDraw::new(&mut cx, &initial);
            draw.begin_pass(&pass, Some(1.0));
            row.begin_always(&mut draw);
            body.begin_always(&mut draw);
            body.end(&mut draw);
            indicator.begin_always(&mut draw);
            indicator.end(&mut draw);
            row.end(&mut draw);
            draw.end_pass(&pass);
        }
        let mut tick = DrawEvent::default();
        tick.redraw_list(indicator.id());
        assert!(tick.draw_list_will_redraw(&cx, row.id()));
        let body_dirty = tick.draw_list_will_redraw(&cx, body.id());
        let mut cache = settled();
        assert_eq!(cache.height(640.0, 3, 7, body_dirty), Some(112.0));
        assert_eq!(cache.height(640.0, 3, 7, true), None);
        cache.invalidate();
        assert_eq!(cache.height(640.0, 3, 7, false), None);
        assert!(cache.paint_dirty);
    }
}
