//! `WaLogView`: the read-only execution output surface (Flutter `_output` of
//! `execution_log_panel.dart`): the shared terminal cell grid with only the rows inside the
//! viewport read and painted, horizontal and vertical scrolling, follow-output (resumed by
//! scrolling back to the end), find highlights, links (Ctrl/Cmd+click, tap) and drag
//! selection with copy.

use makepad_widgets::*;

use super::session::LogSession;
use crate::features::terminal::find::{FindHits, FindMatch, SearchMode};
use crate::features::terminal::grid::{
    CellGrid, GridInput, GridKind, GridPaint, GridSelection, selected_text,
};
use crate::theme;

live_design! {
    use link::theme::*;
    use link::shaders::*;
    use link::widgets::*;
    use crate::theme::*;
    use crate::features::terminal::grid::*;

    pub WaLogView = {{WaLogView}} {
        width: Fill, height: Fill
        scroll_bars: <ScrollBars> { show_scroll_x: true, show_scroll_y: true }
        grid: <WaCellGrid> {}
        draw_hit: { color: #0000 }
    }
}

#[derive(Clone, Debug, DefaultNone)]
pub enum WaLogViewAction {
    None,
    /// The user scrolled the output: following stops, or resumes at the end.
    UserScrolled,
    /// Ctrl/Cmd+F while the output has focus.
    FindRequested,
}

#[derive(Live, LiveHook, Widget)]
pub struct WaLogView {
    #[redraw]
    #[live]
    scroll_bars: ScrollBars,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[live]
    grid: CellGrid,
    #[live]
    draw_hit: DrawColor,
    #[rust]
    pub session: Option<LogSession>,
    #[rust]
    pub follow: bool,
    /// Find matches painted over the rows.
    #[rust]
    pub find: FindHits,
    #[rust]
    reveal: Option<FindMatch>,
    #[rust(GridSelection::new(cx, GridKind::Log))]
    selection: GridSelection,
    #[rust]
    viewport: DVec2,
    #[rust]
    max_scroll: f64,
}

impl WaLogView {
    /// The selected text, with logical lines joined like `renderedText`.
    fn selected_text(&mut self) -> String {
        let Some((start, end)) = self.selection.ordered() else {
            return String::new();
        };
        let Some(session) = self.session.as_mut() else {
            return String::new();
        };
        let lines = session.read(start.row, end.row - start.row + 1);
        selected_text(&lines, start, end)
    }

    /// Searches the output for the panel's find card and reveals the chosen match.
    pub fn run_find(&mut self, cx: &mut Cx, query: &str, mode: SearchMode) {
        match self.session.as_ref() {
            Some(session) => {
                if let Some(target) = self.find.search(session, query, mode) {
                    self.follow = false;
                    self.reveal = Some(target);
                }
            }
            None => self.find.clear(),
        }
        self.redraw(cx);
    }

    pub fn clear_find(&mut self, cx: &mut Cx) {
        self.find.clear();
        self.redraw(cx);
    }

    pub fn clear_selection(&mut self, cx: &mut Cx) {
        self.selection.clear(cx, self.draw_hit.area());
        self.redraw(cx);
    }
}

impl Widget for WaLogView {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        let followed = self.follow;
        let uid = self.widget_uid();
        let area = self.draw_hit.area();
        let before = self.scroll_bars.get_scroll_pos();
        self.scroll_bars
            .handle_main_event(cx, event, scope, &mut Vec::new());
        let hit = self.selection.handle_event(
            cx,
            event,
            scope,
            GridInput {
                owner: area,
                cell: self.grid.cell(),
                session: self.session.as_mut(),
                scroll: &mut self.scroll_bars,
                follow: &mut self.follow,
            },
        );
        match hit {
            Hit::TextCopy(copy) => {
                let text = self.selected_text();
                if !text.is_empty() {
                    *copy.response.borrow_mut() = Some(text);
                }
            }
            Hit::KeyDown(key) if TextInteraction::shortcut(key.modifiers) => match key.key_code {
                KeyCode::KeyF => cx.widget_action(uid, &scope.path, WaLogViewAction::FindRequested),
                KeyCode::KeyA => self.selection.select_all(cx, area, self.session.as_mut()),
                _ => {}
            },
            Hit::KeyFocusLost(_) => self.clear_selection(cx),
            _ => {}
        }
        self.scroll_bars
            .handle_scroll_event(cx, event, scope, &mut Vec::new());
        let after = self.scroll_bars.get_scroll_pos();
        let user_scrolled = (after.y - before.y).abs() > 0.5
            && !matches!(event, Event::NextFrame(_) | Event::TextHandle(_));
        if user_scrolled {
            // Scrolling away pauses following; scrolling back to the end resumes it.
            self.follow = after.y >= self.max_scroll - 1.0;
        }
        if user_scrolled || followed != self.follow {
            cx.widget_action(uid, &scope.path, WaLogViewAction::UserScrolled);
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let (width, height) = self.grid.measure(cx);
        let palette = theme::current_palette();
        let paint = GridPaint::new(&palette);
        self.scroll_bars.begin(cx, walk, self.layout);
        let origin = cx.turtle().pos();
        let (rows, cols) = match self.session.as_ref() {
            Some(session) => (session.line_count(), session.cols()),
            None => (0, 0),
        };
        let content = dvec2(cols as f64 * width, rows as f64 * height);
        let viewport = self.viewport;
        let scroll = self.scroll_bars.get_scroll_pos();
        let visible_height = if viewport.y > 0.0 { viewport.y } else { 2000.0 };
        let first = (scroll.y / height).floor().max(0.0) as usize;
        let count = (visible_height / height).ceil() as usize + 2;
        // Hit surface over the visible viewport.
        self.draw_hit.draw_abs(
            cx,
            Rect {
                pos: origin + scroll,
                size: dvec2(viewport.x.max(1.0), visible_height),
            },
        );
        let area = self.draw_hit.area();
        let hit_rect = area.rect(cx);
        self.grid.begin_layer(cx);
        self.selection.begin_frame(cx, area, self.session.as_ref());
        if let Some(session) = self.session.as_mut()
            && first < rows
        {
            let lines = session.read(first, count.min(rows - first));
            for (index, line) in lines.iter().enumerate() {
                let row = first + index;
                let highlights = self.find.row(row, line.columns.len());
                let span = self.selection.span(row, line.cell_count());
                if let Some(rect) = self.grid.draw_line(
                    cx,
                    dvec2(origin.x, origin.y + row as f64 * height),
                    line,
                    &paint,
                    &highlights,
                    span,
                ) {
                    self.selection.painted(rect, hit_rect);
                }
            }
        }
        cx.walk_turtle(Walk::size(
            Size::Fixed(content.x.max(1.0)),
            Size::Fixed(content.y.max(1.0)),
        ));
        self.scroll_bars.end(cx);
        let viewport = self.scroll_bars.area().rect(cx).size;
        let resized = viewport != self.viewport && viewport.y > 0.0;
        if viewport.y > 0.0 {
            self.viewport = viewport;
            self.max_scroll = (content.y - viewport.y).max(0.0);
            // `end` measures the current content and viewport. Before it, scroll
            // setters clamp against the previous frame (zero on the initial draw).
            if let (Some(target), Some(session)) = (self.reveal.take(), self.session.as_mut()) {
                let y = (target.start_row as f64 * height - viewport.y / 3.0)
                    .clamp(0.0, self.max_scroll);
                let x = (target.start_column(session) as f64 * width - viewport.x / 2.0)
                    .clamp(0.0, (content.x - viewport.x).max(0.0));
                self.scroll_bars.set_scroll_pos(cx, dvec2(x, y));
            } else if self.follow {
                let x = self.scroll_bars.get_scroll_pos().x;
                self.scroll_bars
                    .set_scroll_pos(cx, dvec2(x, self.max_scroll));
            }
        }
        self.selection
            .draw_overlays(cx, area, origin, (width, height));
        // The turtle and visible row range were drawn with `scroll`. Repaint only
        // this list when measurement or positioning changed; ordinary redraw()
        // requests are ignored inside draw. The settled frame schedules nothing.
        if (resized || self.scroll_bars.get_scroll_pos() != scroll)
            && let Some(draw_list) = self.scroll_bars.area().draw_list_id()
        {
            cx.redraw_list_in_draw(draw_list);
        }
        DrawStep::done()
    }
}

impl WaLogViewRef {
    pub fn user_scrolled(&self, actions: &Actions) -> bool {
        actions
            .filter_widget_actions(self.widget_uid())
            .any(|action| matches!(action.cast(), WaLogViewAction::UserScrolled))
    }

    pub fn find_requested(&self, actions: &Actions) -> bool {
        actions
            .filter_widget_actions(self.widget_uid())
            .any(|action| matches!(action.cast(), WaLogViewAction::FindRequested))
    }
}
