use crate::{
    widget::*,
    makepad_derive_widget::*,
    makepad_draw::*,
    makepad_draw::event::TouchState,
    motion::{Motion, Spec, StyleFamily, pulldown_style},
    scroll_bar::{ScrollBar, ScrollAxis, ScrollBarAction},
    scroll_bars::TouchScroll,
};

live_design!{
    link widgets;
    use link::theme::*;
    use link::shaders::*;
    use crate::scroll_bar::ScrollBar;
    
    pub PortalListBase = {{PortalList}} {}
        
    pub PortalList = <PortalListBase> {
        width: Fill, height: Fill,
        capture_overload: true
        scroll_bar: <ScrollBar> {}
        flow: Down
    }
}

/// The maximum number of items that will be shown as part of a smooth scroll animation.
const SMOOTH_SCROLL_MAXIMUM_WINDOW: usize = 20;

enum ScrollState {
    Stopped,
    Pulldown {next_frame: NextFrame, motion: Motion},
    ScrollingTo {target_id: usize, delta: f64, next_frame: NextFrame},
}

fn top_scroll_offset(previous: f64, delta: f64, limit: f64, family: StyleFamily) -> f64 {
    let next = previous + delta;
    if next <= 0.0 || limit == 0.0 || family != StyleFamily::Cupertino || delta <= 0.0 {
        return next.min(limit);
    }
    // Resist additional pull, not the part of the movement still in bounds
    // or movement back towards the list.
    let pull = previous.max(0.0).min(limit);
    let remaining = 1.0 - pull / limit;
    let friction = 0.52 * remaining * remaining;
    (pull + (next - previous.max(0.0)) * friction).min(limit)
}

#[derive(Clone)]
enum ListDrawState {
    Begin,
    Down {index: usize, pos: f64, viewport: Rect},
    Up {index: usize, pos: f64, hit_bottom: bool, viewport: Rect},
    DownAgain {index: usize, pos: f64, viewport: Rect},
    End {viewport: Rect}
}

#[derive(Clone, Debug, DefaultNone)]
pub enum PortalListAction {
    Scroll,
    SmoothScrollReached,
    None
}
impl ListDrawState {
    fn is_down_again(&self) -> bool {
        match self {
            Self::DownAgain {..} => true,
            _ => false
        }
    }
}
#[derive(Live, Widget)]
pub struct PortalList {
    #[redraw] #[rust] area: Area,
    #[walk] walk: Walk,
    #[layout] layout: Layout,
    
    #[rust] range_start: usize,
    #[rust(usize::MAX)] range_end: usize,
    #[rust(0usize)] view_window: usize,
    #[rust(0usize)] visible_items: usize,
    /// Top-edge pull distance. Cupertino defaults to 80px; desktop lists opt in
    /// with a positive distance. Set to zero to turn off the Cupertino rebound.
    #[live] max_pull_down: Option<f64>,
    #[live(true)] align_top_when_empty: bool,
    #[live(false)] grab_key_focus: bool,
    #[live(true)] drag_scrolling: bool,
    #[rust] first_id: usize,
    #[rust] first_scroll: f64,
    #[rust(Vec2Index::X)] vec_index: Vec2Index,
    #[live] scroll_bar: ScrollBar,
    #[live] capture_overload: bool,
    #[live(false)] keep_invisible: bool,
    /// Each item uses its layout index and hits inside its final slot. Only
    /// widgets opting in via Widget::area_events_only are eligible to be skipped.
    #[live(false)] route_item_events: bool,
    #[rust] routes_ready: bool,
    #[rust] item_listeners: Vec<(usize, usize)>,
    #[rust] draw_state: DrawStateWrap<ListDrawState>,
    #[rust] draw_align_list: Vec<AlignItem>,
    #[rust] measuring: bool,
    #[rust] positions_resolved: bool,
    #[rust] paint_index: usize,
    #[rust] detect_tail_in_draw: bool,
    #[live(false)] auto_tail: bool,
    #[live(false)] draw_caching: bool,
    
    #[rust(false)] tail_range: bool,
    #[rust(false)] at_end: bool,
    /// See [`PortalList::end_overflow()`].
    #[rust] end_overflow: Option<f64>,
    #[rust(true)] not_filling_viewport: bool,
    /// The measured rows end within the viewport, so there is nothing to scroll.
    #[rust] fits_viewport: bool,
    #[live(false)] reuse_items: bool,
    
    #[rust] templates: ComponentMap<LiveId, LivePtr>,
    #[rust] items: ComponentMap<usize, WidgetItem>,
    #[rust] reusable_items: Vec<WidgetItem>,
    #[rust] _draw_list_cache: Vec<DrawList>,
    
    //#[rust(DragState::None)] drag_state: DragState,
    #[rust(ScrollState::Stopped)] scroll_state: ScrollState,
    #[rust] touch_scroll: TouchScroll,
    /// Whether the PortalList was actively scrolling during the most recent finger down hit.
    #[rust] was_scrolling: bool,
}


#[derive(Default)]
struct WidgetItem{
    widget: WidgetRef,
    template: LiveId,
    event_order: usize,
    hovered: bool,
}

impl WidgetItem {
    fn listens(&self, cx: &Cx) -> bool {
        if self.hovered || !self.widget.area_events_only() {
            return true;
        }
        let area = self.widget.area();
        cx.fingers.is_area_captured(area) || cx.has_key_focus(area)
    }

    fn dispatch(&self, cx: &mut Cx, event: &Event, scope: &mut Scope, uid: WidgetUid) {
        cx.group_widget_actions(uid, self.widget.widget_uid(), |cx| {
            self.widget.handle_event(cx, event, scope)
        });
    }
}

struct AlignItem {
    align_range: TurtleAlignRange,
    size: DVec2,
    shift: f64,
    index: usize
}

impl AlignItem {
    fn position(&mut self, cx: &mut Cx2d, axis: Vec2Index, pos: f64, measuring: bool) {
        if !measuring {
            cx.shift_align_range(
                &self.align_range,
                DVec2::from_index_pair(axis, pos - self.shift, 0.0),
            );
        }
        self.shift = pos;
    }
}

/// Resolve bottom alignment before any viewport visibility query.
fn final_alignment(
    last_pos: Option<f64>,
    viewport_size: f64,
    measured_tail: bool,
) -> (f64, bool) {
    let Some(last_pos) = last_pos else { return (0.0, false) };
    let shift = viewport_size - last_pos;
    (if measured_tail { shift } else { shift.max(0.0) }, shift >= 0.0 || measured_tail)
}

/// The shift that rests rows fitting the viewport at the top or on the bottom
/// edge, wherever input or an anchor left their offset.
fn fitting_shift(first_pos: f64, last_pos: Option<f64>, viewport_size: f64, align_top: bool) -> f64 {
    match last_pos {
        Some(last_pos) if !align_top => viewport_size - last_pos,
        _ => -first_pos,
    }
}

/// Whether every row of the range is laid out (`rows`: index and size, sorted)
/// and the rows end within the viewport, give or take half a pixel. Rows below
/// a pull-down may cover less than the viewport while later rows are not laid out.
fn rows_fit<T>(
    rows: &[T],
    range_start: usize,
    range_end: usize,
    viewport_size: f64,
    measure: impl Fn(&T) -> (usize, f64),
) -> bool {
    let mut next = range_start;
    let mut total = 0.0;
    for (index, size) in rows.iter().map(measure) {
        if index >= range_end {
            break;
        }
        if index != next {
            return false;
        }
        total += size;
        next += 1;
    }
    next == range_end && total <= viewport_size + 0.5
}

/// How far the range's last row extends below the viewport at its final
/// position (`placed`: index, position, size). `None` while it is not laid out.
fn end_overflow<T>(
    items: &[T],
    range_end: usize,
    viewport_size: f64,
    placed: impl Fn(&T) -> (usize, f64, f64),
) -> Option<f64> {
    items.iter().rev().map(placed)
        .find(|(index, ..)| index.checked_add(1) == Some(range_end))
        .map(|(_, pos, size)| (pos + size - viewport_size).max(0.0))
}

// Layout keeps measured off-screen neighbors too. Resolve the current offset,
// including input received since that layout, without estimating row heights.
fn measured_scroll_anchor<T>(
    first_id: usize,
    first_scroll: f64,
    min_id: usize,
    range_end: usize,
    items: &[T],
    measure: impl Fn(&T) -> (usize, f64),
) -> Option<(usize, f64)> {
    if first_id >= range_end {
        return None;
    }
    let Ok(mut index) = items.binary_search_by_key(&first_id, |item| measure(item).0) else {
        return (first_id >= min_id).then_some((first_id, first_scroll));
    };
    let mut offset = first_scroll;
    while index > 0 && offset > 0.0 && measure(&items[index]).0 > min_id {
        index -= 1;
        offset -= measure(&items[index]).1;
    }
    while index + 1 < items.len() {
        let (id, height) = measure(&items[index]);
        if measure(&items[index + 1]).0 >= range_end || (id >= min_id && offset + height > 0.0) {
            break;
        }
        offset += height;
        index += 1;
    }
    let id = measure(&items[index]).0;
    (id >= min_id && id < range_end).then_some((id, offset))
}

impl LiveHook for PortalList {
    fn before_apply(&mut self, _cx: &mut Cx, apply: &mut Apply, _index: usize, _nodes: &[LiveNode]) {
        if let ApplyFrom::UpdateFromDoc {..} = apply.from {
            self.templates.clear();
        }
    }
    
    // hook the apply flow to collect our templates and apply to instanced childnodes
    fn apply_value_instance(&mut self, cx: &mut Cx, apply: &mut Apply, index: usize, nodes: &[LiveNode]) -> usize {
        if nodes[index].is_instance_prop() {
            if let Some(live_ptr) = apply.from.to_live_ptr(cx, index){
                let id = nodes[index].id;
                self.templates.insert(id, live_ptr);
                // lets apply this thing over all our childnodes with that template
                for (_, item) in self.items.iter_mut() {
                    if item.template == id {
                        item.widget.apply(cx, apply, index, nodes);
                    }
                }
            }
        }
        else {
            cx.apply_error_no_matching_field(live_error_origin!(), index, nodes);
        }
        nodes.skip_node(index)
    }
    
    fn after_apply(&mut self, _cx: &mut Cx, _applyl: &mut Apply, _index: usize, _nodes: &[LiveNode]) {
        self.routes_ready = false;
        if let Flow::Down = self.layout.flow {
            self.vec_index = Vec2Index::Y
        }
        else {
            self.vec_index = Vec2Index::X
        }
        if self.auto_tail{
            self.tail_range = true;
        }
    }
}

impl PortalList {
    
    fn begin(&mut self, cx: &mut Cx2d, walk: Walk) {
        cx.begin_turtle(walk, self.layout);
        self.draw_align_list.clear();
        self.measuring = false;
        self.positions_resolved = false;
        self.paint_index = 0;
    }
    
    fn resolve_positions(&mut self, cx: &mut Cx2d) {
        // Both draw modes use exactly the same current-frame alignment.

        self.at_end = false;
        self.not_filling_viewport = false;
        self.fits_viewport = false;
        self.end_overflow = None;

        let vi = self.vec_index;
        let mut visible_items = 0;

        if let Some(ListDrawState::End {viewport}) = self.draw_state.get() {
            let list = &mut self.draw_align_list;
            if list.len() > 0 {
                list.sort_by( | a, b | a.index.cmp(&b.index));
                let first_index = list.iter().position( | v | v.index == self.first_id).unwrap();
                
                // find the position of the first item in our set
                
                let mut first_pos = self.first_scroll;
                for i in (0..first_index).rev() {
                    let item = &list[i];
                    first_pos -= item.size.index(vi);
                }
                
                // find the position of the last item in the range
                // note that the listview requests items beyond the range so you can pad out the listview 
                // when there is not enough data

                let mut last_pos = self.first_scroll;
                let mut last_item_pos = None;
                for i in first_index..list.len() {
                    let item = &list[i];
                    last_pos += item.size.index(vi);
                    if item.index < self.range_end {
                        last_item_pos = Some(last_pos);
                    }
                    else {
                        break;
                    }
                }
                
                // compute if we are filling the viewport
                // if not we have to trigger a stick-to-top
                if list[0].index == self.range_start {
                    let mut total = 0.0;
                    for item in list.iter() {
                        if item.index >= self.range_end {
                            break;
                        }
                        total += item.size.index(vi);
                    }
                    self.not_filling_viewport = total < viewport.size.index(vi);
                    self.fits_viewport = rows_fit(
                        list,
                        self.range_start,
                        self.range_end,
                        viewport.size.index(vi),
                        |item| (item.index, item.size.index(vi)),
                    );
                }
                
                // in this case we manage the 'pull down' situation when we are at the top;
                // rows that fit have no pull-down and rest at their edge below
                if !self.fits_viewport
                    && list.first().unwrap().index == self.range_start
                    && first_pos > 0.0
                {
                    let family = StyleFamily::current();
                    let active_pull = matches!(self.scroll_state, ScrollState::Pulldown { .. })
                        || self.touch_scroll.is_dragging()
                        || self.touch_scroll.is_flinging();
                    let limit = if active_pull {
                        pulldown_style(family, self.max_pull_down).map_or(0.0, |(limit, _)| limit)
                    } else {
                        0.0
                    };
                    let offset = if first_index != 0 {
                        // The gesture crossed the first row before layout updated its anchor.
                        top_scroll_offset(0.0, first_pos, limit, family)
                    } else {
                        first_pos.min(limit)
                    };
                    if limit == 0.0 {
                        self.touch_scroll.stop_at_edge();
                    }
                    let mut pos = offset;
                    for item in list {
                        item.position(cx, vi, pos, self.measuring);
                        pos += item.size.index(vi);
                        visible_items += 1;
                    }
                    self.first_scroll = offset;
                    self.first_id = self.range_start;
                }
                else {
                    // this is the normal case, however we have to here compute
                    // the 'stick to bottom' case 
                    // Only the measured path follows a giant last row's bottom
                    // using its exact height; readers retain their anchor.
                    let measured_tail = self.measuring && self.tail_range
                        && list.iter().any(|item| item.index.checked_add(1) == Some(self.range_end));
                    let (shift, at_end) = if self.fits_viewport {
                        let viewport_size = viewport.size.index(vi);
                        (fitting_shift(first_pos, last_item_pos, viewport_size, self.align_top_when_empty), true)
                    } else {
                        final_alignment(last_item_pos, viewport.size.index(vi), measured_tail)
                    };
                    self.at_end = at_end;
                    // first we scan upwards and move items in place
                    let mut first_id_changed = false;
                    let start_pos = self.first_scroll + shift;
                    let mut pos = start_pos;
                    for i in (0..first_index).rev() {
                        let item = &mut list[i];
                        let visible = pos > 0.0;
                        pos -= item.size.index(vi);
                        item.position(cx, vi, pos, self.measuring);
                        if visible { // move up
                            self.first_scroll = pos;
                            self.first_id = item.index;
                            first_id_changed = true;
                            if item.index < self.range_end {
                                visible_items += 1;
                            }
                        }
                    }
                    // then we scan downwards
                    let mut pos = start_pos;
                    for i in first_index..list.len() {
                        let item = &mut list[i];
                        item.position(cx, vi, pos, self.measuring);
                        pos += item.size.index(vi);
                        let invisible = pos < 0.0;
                        if invisible { // move down
                            self.first_scroll = pos - item.size.index(vi);
                            self.first_id = item.index;
                            first_id_changed = true;
                        }
                        else if item.index < self.range_end {
                            visible_items += 1;
                        }
                    }
                    // overwrite first scroll for top/bottom aligns if we havent updated already
                    if !first_id_changed {
                        self.first_scroll = start_pos;
                    }
                }
                self.end_overflow = end_overflow(
                    &self.draw_align_list,
                    self.range_end,
                    viewport.size.index(vi),
                    |item| (item.index, item.shift, item.size.index(vi)),
                );
                self.update_scroll_bar(cx);
            }
        }
        else {
            //log!("Draw state not at end in listview, please review your next_visible_item loop")
        }
        self.visible_items = visible_items;
        self.positions_resolved = true;
    }

    fn end(&mut self, cx: &mut Cx2d) {
        if !self.positions_resolved {
            self.resolve_positions(cx);
        }
        let visible_items = self.visible_items;
        let rect = cx.turtle().rect();
        if self.at_end || self.view_window == 0 || self.view_window > visible_items{
            self.view_window = visible_items.max(4) - 3;
        }
        if self.detect_tail_in_draw{
            self.detect_tail_in_draw = false;
            if self.auto_tail && self.at_end{
                self.tail_range = true;
            }
        }
        // Rows that fit have nothing to scroll, so no bar.
        let total_views = if self.fits_viewport {
            1.0
        } else {
            (self.range_end - self.range_start) as f64 / self.view_window as f64
        };
        match self.vec_index {
            Vec2Index::Y => {
                self.scroll_bar.draw_scroll_bar(cx, ScrollAxis::Vertical, rect, dvec2(100.0, rect.size.y * total_views));
            }
            Vec2Index::X => {
                self.scroll_bar.draw_scroll_bar(cx, ScrollAxis::Horizontal, rect, dvec2(rect.size.x * total_views, 100.0));
            }
        }        
        
        if !self.keep_invisible{
            if self.reuse_items{
                let reusable_items = &mut self.reusable_items;
                self.items.retain_visible_with(|v|{
                    reusable_items.push(v);
                });
            }
            else{
                self.items.retain_visible();
            }
        }

        cx.end_turtle_with_area(&mut self.area);
        self.index_item_events(cx);
        self.visible_items = visible_items;
    }

    fn index_item_events(&mut self, cx: &Cx) {
        self.item_listeners.clear();
        self.routes_ready = self.route_item_events;
        if self.routes_ready {
            for (order, (&index, item)) in self.items.iter_mut().enumerate() {
                item.event_order = order;
                if item.listens(cx) {
                    self.item_listeners.push((order, index));
                }
            }
        }
    }

    // Resolve against the painted slots, not first_id/scroll: input may have
    // moved the anchor since the last draw. Both neighbors can hit a shared edge.
    fn slots_at(&self, cx: &Cx, abs: DVec2) -> &[AlignItem] {
        if !self.area.is_valid(cx) || !self.area.clipped_rect(cx).contains(abs) {
            return &[];
        }
        let mut origin = self.area.rect(cx).pos + self.layout.padding.left_top() - self.layout.scroll;
        if let Some(id) = self.area.draw_list_id() {
            let list = &cx.draw_lists[id];
            if list.draw_list_has_clip {
                let shift = list.draw_list_uniforms.view_shift;
                origin += dvec2(shift.x as f64, shift.y as f64);
            }
        }
        let axis = self.vec_index;
        let position = abs.index(axis);
        let origin = origin.index(axis);
        let rows = &self.draw_align_list;
        let start = rows.partition_point(|row| origin + row.shift + row.size.index(axis) < position);
        let rows = &rows[start..];
        &rows[..rows.iter().take_while(|row| origin + row.shift <= position).count()]
    }

    fn dispatch_items(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope, uid: WidgetUid) {
        if !self.routes_ready {
            for item in self.items.values() {
                item.dispatch(cx, event, scope, uid);
            }
            return;
        }

        // Merge transient hit candidates with subscribers in the original
        // dispatch order. A nested control, a captured row, or several fingers
        // may all name the same item; never dispatch an event twice.
        let mut targets = std::mem::take(&mut self.item_listeners);
        let mut include = |index| {
            if let Some(item) = self.items.get(&index) {
                let key = (item.event_order, index);
                if let Err(at) = targets.binary_search(&key) {
                    targets.insert(at, key);
                }
            }
        };
        let mut point = |abs| {
            for row in self.slots_at(cx, abs) {
                include(row.index);
            }
        };
        match event {
            Event::MouseDown(e) => point(e.abs),
            Event::MouseMove(e) => point(e.abs),
            Event::Scroll(e) => point(e.abs),
            Event::TouchUpdate(e) => {
                for touch in &e.touches {
                    if matches!(touch.state, TouchState::Start) {
                        point(touch.abs);
                    }
                }
            }
            Event::KeyFocus(e) | Event::KeyFocusLost(e) => {
                // Focus can be assigned programmatically, including to a row
                // that hasn't seen a pointer since it was mounted.
                for (&index, item) in self.items.iter() {
                    let area = item.widget.area();
                    if !area.is_empty() && (area == e.focus || area == e.prev) {
                        include(index);
                    }
                }
            }
            Event::TextHandle(e) if e.action.phase == TextHandlePhase::Start || !cx.has_key_focus(e.owner) => {
                // A handle can start outside the owner's slot and cancellation
                // can outlive its focus.
                for (&index, item) in self.items.iter() {
                    if item.widget.area() == e.owner {
                        include(index);
                    }
                }
            }
            _ => {}
        }
        targets.retain(|&(_, index)| {
            let item = &mut self.items[index];
            item.dispatch(cx, event, scope, uid);
            match event {
                Event::MouseMove(e) => {
                    let over = e.handled.get();
                    item.hovered = !over.is_empty() && over == item.widget.area();
                }
                // Release over a captured area establishes hover even if there
                // was no preceding move. Capture clears after dispatch.
                Event::MouseUp(e) => {
                    let area = item.widget.area();
                    if cx.fingers.is_area_captured(area) && area.clipped_rect(cx).contains(e.abs) {
                        item.hovered = true;
                    }
                }
                Event::MouseLeave(_) => item.hovered = false,
                _ => {}
            }
            item.listens(cx)
        });
        self.item_listeners = targets;
    }
    
    /// Opt in to exact measurement followed by final-position painting.
    /// Call immediately before `next_visible_item`. That loop must only measure
    /// each requested item, advancing its turtle by the prepared snapshot's
    /// exact extent. It must not emit primitives or replace live hit areas.
    /// Then exhaust `next_final_item` and paint the same prepared snapshots.
    /// Ordinary consumers keep their existing single-pass drawing behavior.
    pub fn begin_measurement(&mut self) {
        self.measuring = true;
    }

    /// Final current-frame placement, after Up scans, underfill and tail
    /// alignment. The returned viewport is safe for glyph visibility queries:
    /// unlike preliminary measurement origins it will never subsequently move.
    /// Every measured in-range item is returned, including neighbors needed
    /// for selection/anchor geometry; callers may clip painting to the viewport.
    pub fn next_final_item(&mut self, cx: &mut Cx2d) -> Option<(usize, Walk, Rect)> {
        if !self.measuring {
            return None;
        }
        let Some(ListDrawState::End {viewport}) = self.draw_state.get() else {
            return None;
        };
        if !self.positions_resolved {
            self.resolve_positions(cx);
        }
        while let Some(item) = self.draw_align_list.get(self.paint_index) {
            self.paint_index += 1;
            if item.index < self.range_start || item.index >= self.range_end {
                continue;
            }
            let pos = viewport.pos + DVec2::from_index_pair(self.vec_index, item.shift, 0.0);
            return Some((item.index, Walk {
                abs_pos: Some(pos),
                margin: Default::default(),
                width: Size::Fixed(item.size.x),
                height: Size::Fixed(item.size.y),
            }, viewport));
        }
        None
    }

    
    /// Returns the index of the next visible item that will be drawn by this PortalList.
    pub fn next_visible_item(&mut self, cx: &mut Cx2d) -> Option<usize> {
        let vi = self.vec_index;
        let layout = if vi == Vec2Index::Y { Layout::flow_down() } else { Layout::flow_right() };
        if let Some(draw_state) = self.draw_state.get() {
            match draw_state {
                ListDrawState::Begin => {
                    // Sanity check: warn on the first item ID being outside of the previously-set item range.
                    // This check is done here rather than in `begin()`, as most PortalList usage doesn't set
                    // the item range properly until right before looping over `next_visible_items()`.
                    #[cfg(debug_assertions)]
                    if self.fails_sanity_check_first_id_within_item_range() {
                        warning!("PortalList: first_id {} is greater than range_end {}.\n\
                            --> Check that you have set the correct item range and first item ID!",
                            self.first_id, self.range_end,
                        );
                    }

                    let viewport = cx.turtle().padded_rect();
                    self.draw_state.set(ListDrawState::Down {
                        index: self.first_id,
                        pos: self.first_scroll,
                        viewport,
                    });
                    match vi {
                        Vec2Index::Y => {
                            cx.begin_turtle(Walk {
                                abs_pos: Some(dvec2(viewport.pos.x, viewport.pos.y + self.first_scroll)),
                                margin: Default::default(),
                                width: Size::Fill,
                                height: Size::Fit
                            }, layout);
                        }
                        Vec2Index::X => {
                            cx.begin_turtle(Walk {
                                abs_pos: Some(dvec2(viewport.pos.x + self.first_scroll, viewport.pos.y)),
                                margin: Default::default(),
                                width: Size::Fit,
                                height: Size::Fill
                            }, layout);
                        }
                    }
                    return Some(self.first_id);
                }
                ListDrawState::Down {index, pos, viewport} | ListDrawState::DownAgain {index, pos, viewport} => {
                    let is_down_again = draw_state.is_down_again();
                    let did_draw = if self.measuring { index < self.range_end } else { cx.turtle_has_align_items() };
                    let align_range = cx.get_turtle_align_range();
                    let rect = cx.end_turtle();
                    self.draw_align_list.push(AlignItem {
                        align_range,
                        shift: pos, 
                        size: rect.size,
                        index
                    });
                    
                    if !did_draw || pos + rect.size.index(vi) > viewport.size.index(vi) {
                        // lets scan upwards
                        if self.first_id > self.range_start && !is_down_again {
                            self.draw_state.set(ListDrawState::Up {
                                index: self.first_id - 1,
                                pos: self.first_scroll,
                                hit_bottom: index >= self.range_end,
                                viewport
                            });
                            match vi {
                                Vec2Index::Y => {
                                    cx.begin_turtle(Walk {
                                        abs_pos: Some(dvec2(viewport.pos.x, viewport.pos.y)),
                                        margin: Default::default(),
                                        width: Size::Fill,
                                        height: Size::Fit
                                    }, layout);
                                }
                                Vec2Index::X => {
                                    cx.begin_turtle(Walk {
                                        abs_pos: Some(dvec2(viewport.pos.x, viewport.pos.y)),
                                        margin: Default::default(),
                                        width: Size::Fit,
                                        height: Size::Fill
                                    }, layout);
                                }
                            }
                            return Some(self.first_id - 1);
                        }
                        else {
                            self.draw_state.set(ListDrawState::End {viewport});
                            return None
                        }
                    }
                    if is_down_again {
                        self.draw_state.set(ListDrawState::DownAgain {
                            index: index + 1,
                            pos: pos + rect.size.index(vi),
                            viewport
                        });
                    }
                    else {
                        self.draw_state.set(ListDrawState::Down {
                            index: index + 1,
                            pos: pos + rect.size.index(vi),
                            viewport
                        });
                    }
                    match vi {
                        Vec2Index::Y => {
                            cx.begin_turtle(Walk {
                                abs_pos: Some(dvec2(viewport.pos.x, viewport.pos.y + pos + rect.size.index(vi))),
                                margin: Default::default(),
                                width: Size::Fill,
                                height: Size::Fit
                            }, layout);
                        }
                        Vec2Index::X => {
                            cx.begin_turtle(Walk {
                                abs_pos: Some(dvec2(viewport.pos.x + pos + rect.size.index(vi), viewport.pos.y)),
                                margin: Default::default(),
                                width: Size::Fit,
                                height: Size::Fill
                            }, layout);
                        }
                    }
                    return Some(index + 1);
                }
                ListDrawState::Up {index, pos, hit_bottom, viewport} => {
                    let did_draw = if self.measuring { index >= self.range_start && index < self.range_end } else { cx.turtle_has_align_items() };
                    let align_range = cx.get_turtle_align_range();
                    let rect = cx.end_turtle();
                    self.draw_align_list.push(AlignItem {
                        align_range,
                        size: rect.size,
                        shift: 0.0,
                        index
                    });
                    if index == self.range_start {
                        // we are at range start, but if we snap to top, we might need to walk further down as well
                        // therefore we now go 'down again' to make sure we have enough visible items
                        // if we snap to the top 
                        if pos - rect.size.index(vi) > 0.0 {
                            // scan the tail
                            if let Some(last_index) = self.draw_align_list.iter().map( | v | v.index).max() {
                                // lets sum up all the items
                                let total_height: f64 = self.draw_align_list.iter().map( | v | v.size.index(vi)).sum();
                                self.draw_state.set(ListDrawState::DownAgain {
                                    index: last_index + 1,
                                    pos: total_height,
                                    viewport
                                });
                                cx.begin_turtle(Walk {
                                    abs_pos: Some(dvec2(viewport.pos.x, viewport.pos.y + total_height)),
                                    margin: Default::default(),
                                    width: Size::Fill,
                                    height: Size::Fit
                                }, Layout::flow_down());
                                return Some(last_index + 1);
                            }
                        }
                        self.draw_state.set(ListDrawState::End {viewport});
                        return None
                    }
                    
                    if !did_draw || pos < if hit_bottom {-viewport.size.index(vi)} else {0.0} {
                        self.draw_state.set(ListDrawState::End {viewport});
                        return None
                    }
                    
                    self.draw_state.set(ListDrawState::Up {
                        index: index - 1,
                        hit_bottom,
                        pos: pos - rect.size.index(vi),
                        viewport
                    });
                    
                    cx.begin_turtle(Walk {
                        abs_pos: Some(dvec2(viewport.pos.x, viewport.pos.y)),
                        margin: Default::default(),
                        width: Size::Fill,
                        height: Size::Fit
                    }, Layout::flow_down());
                    
                    return Some(index - 1);
                }
                _ => ()
            }
        }
        None
    }
    
    /// Creates a new widget from the given `template` or returns an existing widget,
    /// if one already exists with the same `entry_id`.
    ///
    /// If you care whether the widget already existed or not, use [`PortalList::item_with_existed()`] instead.
    ///
    /// ## Return
    /// * If a widget already existed for the given `entry_id` and `template`,
    ///   this returns a reference to that widget.
    /// * If a new widget was created successfully, this returns a reference to that new widget.
    /// * If the given `template` could not be found, this returns `None`.
    pub fn item(&mut self, cx: &mut Cx, entry_id: usize, template: LiveId) -> WidgetRef {
        self.item_with_existed(cx, entry_id, template).0
    }

    /// Creates a new widget from the given `template` or returns an existing widget,
    /// if one already exists with the same `entry_id` and `template`.
    ///
    /// * If you only want to check whether the item already existed without creating one,
    ///   use [`PortalList::get_item()`] instead.
    /// * If you don't care whether the widget already existed or not, use [`PortalList::item()`] instead.
    ///
    /// ## Return
    /// * If a widget of the same `template` already existed for the given `entry_id`,
    ///   this returns a tuple of that widget and `true`.
    /// * If a new widget was created successfully, either because an item with the given `entry_id`
    ///   did not exist or because the existing item with the given `entry_id` did not use the given `template`,
    ///   this returns a tuple of that widget and `false`.
    /// * If the given `template` could not be found, this returns `None`.
    pub fn item_with_existed(&mut self, cx: &mut Cx, entry_id: usize, template: LiveId) -> (WidgetRef, bool) {
        use std::collections::hash_map::Entry;
        // Until the next completed draw there can be new or replaced owners.
        self.routes_ready = false;
        if let Some(ptr) = self.templates.get(&template) {
            match self.items.entry(entry_id) {
                Entry::Occupied(mut occ) => {
                    if occ.get().template == template {
                        (occ.get().widget.clone(), true)
                    } else {
                        let widget_ref =  if let Some(pos) = self.reusable_items.iter().position(|v| v.template == template){
                            self.reusable_items.remove(pos).widget
                        }
                        else{
                            WidgetRef::new_from_ptr(cx, Some(*ptr))
                        };
                        occ.insert(WidgetItem{
                            template, 
                            widget:widget_ref.clone(),
                            ..Default::default()
                        });
                        (widget_ref, false)
                    }
                }
                Entry::Vacant(vac) => {
                    let widget_ref =  if let Some(pos) = self.reusable_items.iter().position(|v| v.template == template){
                        self.reusable_items.remove(pos).widget
                    }
                    else{
                        WidgetRef::new_from_ptr(cx, Some(*ptr))
                    };
                    vac.insert(WidgetItem{
                        template, 
                        widget: widget_ref.clone(),
                        ..Default::default()
                    });
                    (widget_ref, false)
                }
            }
        } else {
            warning!("Template not found: {template}. Did you add it to the <PortalList> instance in `live_design!{{}}`?");
            (WidgetRef::empty(), false)
        }
    }

    /// Returns the "start" position of the item with the given `entry_id`
    /// relative to the "start" position of the PortalList.
    ///
    /// * For vertical lists, the start position is the top of the item
    ///   relative to the top of the PortalList.
    /// * For horizontal lists, the start position is the left side of the item
    ///   relative to the left side of the PortalList.
    ///
    /// Returns `None` if the item with the given `entry_id` does not exist
    /// or if the item's area rectangle is zero.
    ///
    /// TODO: FIXME: this may not properly handle bottom-up lists
    ///              or lists that go from right to left.
    pub fn position_of_item(&self, cx: &Cx, entry_id: usize) -> Option<f64> {
        const ZEROED: Rect = Rect { pos: DVec2 { x: 0.0, y: 0.0 }, size: DVec2 { x: 0.0, y: 0.0 } };

        if let Some(item) = self.items.get(&entry_id) {
            let item_rect = item.widget.area().rect(cx);
            if item_rect == ZEROED {
                return None;
            }
            let self_rect = self.area.rect(cx);
            if self_rect == ZEROED {
                return None;
            }
            let vi = self.vec_index;
            Some(item_rect.pos.index(vi) - self_rect.pos.index(vi))
        } else {
            None
        }
    }
    
    /// Returns a reference to the template and widget for the given `entry_id`.
    pub fn get_item(&self, entry_id: usize) -> Option<(LiveId,WidgetRef)> {
        if let Some(item) = self.items.get(&entry_id){
            Some((item.template.clone(), item.widget.clone()))
        }
        else{
            None
        }
    }
    
    // An empty range parks the anchor at its start until rows arrive.
    fn last_id(&self) -> usize {
        self.range_end.saturating_sub(1).max(self.range_start)
    }

    pub fn set_item_range(&mut self, cx: &mut Cx, range_start: usize, range_end: usize) {
        if self.range_start == range_start && self.range_end == range_end {
            return;
        }
        // Callers can install a remapped reader anchor before publishing the new range.
        let parked = self.range_start == self.range_end
            && (self.first_id, self.first_scroll) == (self.range_start, 0.0);
        self.range_start = range_start;
        self.range_end = range_end;
        if self.tail_range {
            self.first_id = self.last_id();
            self.first_scroll = 0.0;
        } else if parked || self.first_id < range_start {
            self.first_id = range_start;
            self.first_scroll = 0.0;
        } else if self.first_id >= range_end {
            self.first_id = self.last_id();
            self.first_scroll = 0.0;
        }
        self.update_scroll_bar(cx);
    }
    
    pub fn update_scroll_bar(&mut self, cx: &mut Cx) {
        // During a drag the thumb owns its position. Syncing an estimated row
        // back to it can clamp it to the end before the final move arrives.
        if self.scroll_bar.is_area_captured(cx) {
            return;
        }
        let scroll_pos = ((self.first_id - self.range_start) as f64 / ((self.range_end - self.range_start).max(self.view_window + 1) - self.view_window) as f64) * self.scroll_bar.get_scroll_view_total();
        // move the scrollbar to the right 'top' position
        self.scroll_bar.set_scroll_pos_no_action(cx, scroll_pos);
    }

    /// Scrolls selection handles without retaining touch inertia or pulldown.
    pub fn scroll_selection(&mut self, cx: &mut Cx, delta: f64) {
        self.touch_scroll.reset();
        self.scroll_state = ScrollState::Stopped;
        self.tail_range = false;
        self.delta_top_scroll(cx, -delta, true, false);
        self.area.redraw(cx);
    }

    /// Sets the current scroll offset (`first_scroll`) based on the given `delta` value.
    ///
    /// ## Arguments
    /// * `delta`: The amount to scroll by.
    ///    A positive value scrolls upwards towards the top of the list,
    ///    while a negative value scrolls downwards towards the bottom of the list.
    /// * `clip_top`: Always clamp to the top when `true`, even on lists that allow
    ///    pulldown. When `false`, the platform and the list's `max_pull_down` decide.
    /// * `transition_to_pulldown`: Rebound immediately if a wheel or fling moves
    ///    beyond the top on a list that allows it. A drag can pull until release.
    fn delta_top_scroll(
        &mut self,
        cx: &mut Cx,
        delta: f64,
        clip_top: bool,
        transition_to_pulldown: bool,
    ) {
        let previous_scroll = self.first_scroll;
        if self.range_start == self.range_end {
            self.first_scroll = 0.0;
        } else if self.first_id == self.range_start {
            let family = StyleFamily::current();
            let style = if clip_top {
                None
            } else {
                pulldown_style(family, self.max_pull_down)
            };
            let limit = style.map_or(0.0, |(limit, _)| limit);
            self.first_scroll = top_scroll_offset(previous_scroll, delta, limit, family);
            if delta > 0.0 && self.first_scroll == 0.0 {
                self.touch_scroll.stop_at_edge();
            }
            if transition_to_pulldown {
                if let Some((_, spec)) = style {
                    self.start_pulldown(cx, spec);
                }
            }
        } else {
            self.first_scroll += delta;
        }
        // Stop a downwards scroll when we reach the end of the list.
        if self.at_end && delta < 0.0 {
            self.was_scrolling = false;
            self.scroll_state = ScrollState::Stopped;
            self.touch_scroll.stop_at_edge();
        }
        // Pixel scrolling within one item does not change the index-based bar
        // position, but must still reveal the thumb.
        if self.first_scroll != previous_scroll {
            self.scroll_bar.show_thumb(cx);
        }
        self.update_scroll_bar(cx);
    }

    fn start_pulldown(&mut self, cx: &mut Cx, spec: Spec) -> bool {
        if self.fits_viewport || self.first_id != self.range_start || self.first_scroll <= 0.0 {
            return false;
        }
        self.touch_scroll.reset();
        self.scroll_state = ScrollState::Pulldown {
            next_frame: cx.new_next_frame(),
            motion: Motion::new(self.first_scroll, 0.0, 0.0, spec),
        };
        true
    }

    fn advance_pulldown(&mut self, cx: &mut Cx, event: &Event) -> bool {
        let ScrollState::Pulldown { next_frame, motion } = &mut self.scroll_state else {
            return false;
        };
        let Event::NextFrame(frame) = event else {
            return false;
        };
        if !frame.set.contains(next_frame) {
            return false;
        }
        if self.fits_viewport || self.first_id != self.range_start || self.first_scroll <= 0.0 {
            self.was_scrolling = false;
            self.scroll_state = ScrollState::Stopped;
            return false;
        }
        let sample = motion.sample(frame.time);
        let changed = self.first_scroll != sample.value;
        self.first_scroll = sample.value;
        if sample.settled {
            self.was_scrolling = false;
            self.scroll_state = ScrollState::Stopped;
        } else {
            *next_frame = cx.new_next_frame();
        }
        changed
    }

    /// Returns `true` if currently at the end of the list, meaning that the lasat item
    /// is visible in the viewport.
    pub fn is_at_end(&self) -> bool {
        self.at_end
    }

    /// How far the last item extends below the viewport in the most recent
    /// layout: `Some(0.0)` when the end is fully visible, `None` while the last
    /// item is too far below to be laid out. Unlike [`Self::is_at_end()`] this
    /// measures the remaining scroll distance near the end.
    pub fn end_overflow(&self) -> Option<f64> {
        self.end_overflow
    }

    /// Returns the number of items that are currently visible in the viewport,
    /// including partially visible items.
    pub fn visible_items(&self) -> usize {
        self.visible_items
    }

    /// Returns `true` if this sanity check fails: the first item ID is within the item range.
    ///
    /// Returns `false` if the sanity check passes as expected.
    pub fn fails_sanity_check_first_id_within_item_range(&self) -> bool {
        !self.tail_range
            && (self.first_id > self.range_end)
    }

    /// Initiates a smooth scrolling animation to the specified target item in the list.
    ///
    /// ## Arguments
    /// * `target_id`: The ID (index) of the item to scroll to.
    /// * `speed`: A positive floating-point value that controls the speed of the animation.
    ///    The `speed` will always be treated as an absolute value, with the direction of the scroll
    ///    (up or down) determined by whether `target_id` is above or below the current item.
    /// * `max_items_to_show`: The maximum number of items to show during the scrolling animation.
    ///    If `None`, the default value of 20 is used.
    ///
    /// ## Example
    /// ```rust,ignore
    /// // Scrolls to item 42 at speed 100.0, including at most 30 items in the scroll animation.
    /// smooth_scroll_to(&mut cx, 42, 100.0, Some(30));
    /// ```
    pub fn smooth_scroll_to(&mut self, cx: &mut Cx, target_id: usize, speed: f64, max_items_to_show: Option<usize>) {
        if self.items.is_empty() { return };
        if target_id < self.range_start || target_id > self.range_end { return };

        let max_items_to_show = max_items_to_show.unwrap_or(SMOOTH_SCROLL_MAXIMUM_WINDOW);
        let scroll_direction: f64;
        let starting_id: Option<usize>;
        if target_id > self.first_id {
            // Scrolling down to a larger item index
            scroll_direction = -1.0;
            starting_id = ((target_id.saturating_sub(self.first_id)) > max_items_to_show)
                .then_some(target_id.saturating_sub(max_items_to_show));
        } else {
            // Scrolling up to a smaller item index
            scroll_direction = 1.0;
            starting_id = ((self.first_id.saturating_sub(target_id)) > max_items_to_show)
                .then_some(target_id + max_items_to_show);
        };

        // First, if the target_id was too far away, jump directly to a closer starting_id.
        if let Some(start) = starting_id {
            self.first_id = start;
        }
        // Then, we kick off the actual smooth scroll process.
        self.touch_scroll.reset();
        self.scroll_state = ScrollState::ScrollingTo {
            target_id,
            delta: speed.abs() * scroll_direction as f64,
            next_frame: cx.new_next_frame()
        };
    }

    /// Trigger an scrolling animation to the end of the list
    ///
    /// ## Arguments
    /// * `speed`: This value controls how fast the scrolling animation is.
    ///    Note: This number should be large enough to reach the end, so it is important to
    ///    test the passed number. TODO provide a better implementation to ensure that the end
    ///    is always reached, no matter the speed value.
    /// * `max_items_to_show`: The maximum number of items to show during the scrolling animation.
    ///    If `None`, the default value of 20 is used.
    pub fn smooth_scroll_to_end(&mut self, cx: &mut Cx, speed: f64, max_items_to_show: Option<usize>) {
        if self.items.is_empty() { return };

	let speed = speed * self.range_end as f64;
	self.smooth_scroll_to(cx, self.range_end, speed, max_items_to_show);
    }
}


impl Widget for PortalList {

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if matches!(event, Event::TextHandle(handle) if handle.action.phase == TextHandlePhase::Start) {
            self.touch_scroll.reset();
            self.scroll_state = ScrollState::Stopped;
        }
        let uid = self.widget_uid();
        
        let mut scroll_to = None;
        self.scroll_bar.handle_event_with(cx, event, &mut | _cx, action | {
            // snap the scrollbar to a top-index with scroll_pos 0
            if let ScrollBarAction::Scroll {scroll_pos, view_total, view_visible} = action {
                scroll_to = Some((scroll_pos, scroll_pos+0.5 >= view_total - view_visible))
            }
        });
        if let Some((scroll_to, at_end)) = scroll_to {
            self.touch_scroll.reset();
            self.scroll_state = ScrollState::Stopped;
            self.tail_range = at_end && self.auto_tail;
            self.first_id = if self.tail_range {
                // An estimated window can end before a tall final row is measured.
                self.last_id()
            } else {
                let offset = ((scroll_to / self.scroll_bar.get_scroll_view_visible()) * self.view_window as f64) as usize;
                self.range_start.saturating_add(offset).min(self.last_id())
            };
            self.first_scroll = 0.0;
            cx.widget_action(uid, &scope.path, PortalListAction::Scroll);
            self.was_scrolling = false;
            self.area.redraw(cx);
        }

        self.dispatch_items(cx, event, scope, uid);
        
        if !self.area.is_valid(cx) {
            self.touch_scroll.reset();
            self.scroll_state = ScrollState::Stopped;
        }
        if matches!(
            event,
            Event::Pause | Event::Background | Event::AppLostFocus
        ) && matches!(self.scroll_state, ScrollState::Pulldown { .. })
        {
            self.scroll_state = ScrollState::Stopped;
            self.was_scrolling = false;
            self.first_scroll = 0.0;
            self.area.redraw(cx);
        }
        let child_scrolled = if let Event::TouchUpdate(update) = event {
            update.touches.iter().any(|touch| matches!(touch.state, TouchState::Move) && !touch.handled.get().is_empty())
        } else { false };
        if child_scrolled {
            self.touch_scroll.reset();
        }
        match &mut self.scroll_state {
            ScrollState::ScrollingTo {target_id, delta, next_frame} => {
                if let Some(_) = next_frame.is_event(event) {
                    let target_id = *target_id;

                    let distance_to_target = target_id as isize - self.first_id as isize;
                    let target_passed = distance_to_target.signum() == delta.signum() as isize;
                    // check to see if we passed the target and fix it. this may happen if the delta is too high,
                    // so we can just correct the first id, since the animation isn't being smooth anyways.
                    if target_passed {
                        self.first_id = target_id;
                        self.area.redraw(cx);
                    }

                    let distance_to_target = target_id as isize - self.first_id as isize;

                    // If the target is under first_id (its bigger than it), and end is reached,
                    // first_id would never be the target, so we just take it as reached.
                    let target_visible_at_end = self.at_end && target_id > self.first_id;
                    let target_reached = distance_to_target == 0 || target_visible_at_end;

                    if !target_reached {
                        *next_frame = cx.new_next_frame();
                        let delta = *delta;
                        // Don't enable the pulldown animation when scrolling to a specific item.
                        self.delta_top_scroll(cx, delta, true, false);
                        cx.widget_action(uid, &scope.path, PortalListAction::Scroll);
                        self.area.redraw(cx);
                    } else {
                        self.was_scrolling = false;
                        self.scroll_state = ScrollState::Stopped;
                        cx.widget_action(uid, &scope.path, PortalListAction::SmoothScrollReached);
                    }
                }
            }
            ScrollState::Pulldown { .. } => {
                if self.advance_pulldown(cx, event) {
                    self.scroll_bar.show_thumb(cx);
                    cx.widget_action(uid, &scope.path, PortalListAction::Scroll);
                    self.area.redraw(cx);
                }
            }
            _=>()
        }
        let vi = self.vec_index;
        let is_scroll = if let Event::Scroll(_) = event {true} else {false};
        if self.scroll_bar.is_area_captured(cx){
            self.scroll_state = ScrollState::Stopped;
            self.touch_scroll.reset();
        }
        if !self.scroll_bar.is_area_captured(cx) || is_scroll{ 
            match event.hits_with_capture_overload(cx, self.area, self.capture_overload) {
                // Rows that fit leave the wheel to an enclosing scroller.
                Hit::FingerScroll(e) if !self.fits_viewport => {
                    self.tail_range = false;
                    self.detect_tail_in_draw = true;
                    self.was_scrolling = false;
                    self.scroll_state = ScrollState::Stopped;
                    self.touch_scroll.reset();
                    self.delta_top_scroll(cx, -e.scroll.index(vi), false, true);
                    cx.widget_action(uid, &scope.path, PortalListAction::Scroll);
                    self.area.redraw(cx);
                },
                
                Hit::KeyDown(ke) => match ke.key_code {
                    KeyCode::Home => {
                        self.first_id = self.range_start;
                        self.first_scroll = 0.0;
                        self.tail_range = false;
                        self.update_scroll_bar(cx);
                        self.area.redraw(cx);
                    },
                    KeyCode::End => {
                        self.first_id = self.last_id();
                        self.first_scroll = 0.0;
                        if self.auto_tail {
                            self.tail_range = true;
                        }
                        self.update_scroll_bar(cx);
                        self.area.redraw(cx);
                    },
                    KeyCode::PageUp => {
                        self.first_id = self.first_id.saturating_sub(self.view_window).max(self.range_start);
                        self.first_scroll = 0.0;
                        self.tail_range = false;
                        self.update_scroll_bar(cx);
                        self.area.redraw(cx);
                    },
                    KeyCode::PageDown => {
                        self.first_id = self.first_id.saturating_add(self.view_window).min(self.last_id());
                        self.first_scroll = 0.0;
                        self.detect_tail_in_draw = true;
                        self.update_scroll_bar(cx);
                        self.area.redraw(cx);
                    },
                    KeyCode::ArrowDown => {
                        self.first_id = self.first_id.saturating_add(1).min(self.last_id());
                        self.detect_tail_in_draw = true;
                        self.first_scroll = 0.0;
                        self.update_scroll_bar(cx);
                        self.area.redraw(cx);
                    },
                    KeyCode::ArrowUp => {
                        if self.first_id > 0 {
                            self.first_id -= 1;
                            if self.first_id < self.range_start {
                                self.first_id = self.range_start;
                            }
                            self.first_scroll = 0.0;
                            self.area.redraw(cx);
                            self.tail_range = false;
                            self.update_scroll_bar(cx);
                        }
                    },
                    _ => ()
                }
                Hit::FingerDown(fe) => {
                    // Mouse presses stop existing motion, but only touch pans content.
                    if self.grab_key_focus {
                        cx.set_key_focus(self.area);
                    }
                    self.tail_range = false;
                    self.was_scrolling = self.touch_scroll.is_panning() || self.touch_scroll.is_flinging()
                        || !matches!(self.scroll_state, ScrollState::Stopped);
                    self.touch_scroll.reset();
                    self.scroll_state = ScrollState::Stopped;
                    if self.drag_scrolling && fe.is_primary_hit() {
                        let point = match vi { Vec2Index::X => dvec2(fe.abs.y, fe.abs.x), Vec2Index::Y => fe.abs };
                        self.touch_scroll.begin(point, fe.time, fe.device.is_touch());
                    }
                }
                Hit::FingerMove(e) => {
                    // Mouse drags belong to child text selection, including its cursor.
                    let point = match vi { Vec2Index::X => dvec2(e.abs.y, e.abs.x), Vec2Index::Y => e.abs };
                    if let Some(delta) = self.touch_scroll.move_to(point, e.time) {
                        if self.fits_viewport {
                            // Rows that fit have nothing to pan: leave the touch unclaimed for
                            // an enclosing scroller, with no pull-down or fling.
                            self.touch_scroll.reset();
                        } else {
                            cx.set_cursor(MouseCursor::Default);
                            if let Event::TouchUpdate(update) = event {
                                for touch in &update.touches {
                                    if matches!(touch.state, TouchState::Move) {
                                        touch.handled.set(self.area);
                                    }
                                }
                            }
                            self.delta_top_scroll(cx, -delta, false, false);
                            cx.widget_action(uid, &scope.path, PortalListAction::Scroll);
                            self.area.redraw(cx);
                        }
                    }
                }
                Hit::FingerUp(fe) if fe.is_primary_hit() => {
                    self.touch_scroll.release(fe.time);
                    let rebound = pulldown_style(StyleFamily::current(), self.max_pull_down)
                        .is_some_and(|(_, spec)| self.start_pulldown(cx, spec));
                    if !rebound && !self.touch_scroll.is_flinging() {
                        self.was_scrolling = false;
                    }
                }
                Hit::FingerLongPress(_) => self.touch_scroll.reset(),
                Hit::KeyFocus(_) => {
                }
                Hit::KeyFocusLost(_) => {
                }
                _ => ()
            }
        }
        if let Some(delta) = self.touch_scroll.frame(cx, event) {
            if self.fits_viewport {
                self.touch_scroll.reset();
            } else {
                self.delta_top_scroll(cx, -delta, false, true);
                cx.widget_action(uid, &scope.path, PortalListAction::Scroll);
                self.area.redraw(cx);
            }
        }
    }
    
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope:&mut Scope, walk: Walk) -> DrawStep {
        if self.draw_state.begin(cx, ListDrawState::Begin) {
            self.begin(cx, walk);
            return DrawStep::make_step()
        }
        // ok so if we are
        if let Some(_) = self.draw_state.get() {
            self.end(cx);
            self.draw_state.end();
        }
        DrawStep::done()
    }
}

impl PortalListRef {
    /// Sets the first item to be shown and its scroll offset.
    ///
    /// On the next draw pass, this PortalList will draw the item with the given `id`
    /// as the first item in the list, and will set the *scroll offset*
    /// (from the top of the viewport to the beginning of the first item)
    /// to the given value `s`.
    pub fn set_first_id_and_scroll(&self, id: usize, s: f64) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.first_id = id;
            inner.first_scroll = s;
        }
    }
    
    /// Sets the first item to be shown by this PortalList to the item with the given `id`.
    pub fn set_first_id(&self, id: usize) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.first_id = id;
        }
    }
    
    /// Returns the ID of the item currently shown as the first item in this PortalList.
    pub fn first_id(&self) -> usize {
        if let Some(inner) = self.borrow() {
            inner.first_id
        }
        else {
            0
        }
    }
    /// A measured content anchor at the current scroll position. `min_id`
    /// excludes leading decoration (for example a history-loading sentinel).
    /// Unlike widget rectangles, the offset includes pending drag/flick input.
    /// If input moved beyond the measured window, returns its nearest measured
    /// row with the unconsumed pixel offset, for the next layout to resolve.
    pub fn scroll_anchor(&self, min_id: usize) -> Option<(usize, f64)> {
        let inner = self.borrow()?;
        measured_scroll_anchor(
            inner.first_id,
            inner.first_scroll,
            min_id.max(inner.range_start),
            inner.range_end,
            &inner.draw_align_list,
            |item| (item.index, item.size.index(inner.vec_index)),
        )
    }

    /// Whether the measured content is shorter than the viewport.
    pub fn not_filling_viewport(&self) -> bool {
        self.borrow().is_some_and(|inner| inner.not_filling_viewport)
    }

    
    /// Enables whether the PortalList auto-tracks the last item in the list.
    ///
    /// If `true`, the PortalList will continually scroll to the last item in the list
    /// automatically, as new items are added.
    /// If `false`, the PortalList will not auto-scroll to the last item.
    pub fn set_tail_range(&self, tail_range: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.tail_range = tail_range
        }
    }

    /// See [`PortalList::is_at_end()`].
    pub fn is_at_end(&self) -> bool {
        let Some(inner) = self.borrow() else { return false };
        inner.is_at_end()
    }

    /// See [`PortalList::end_overflow()`].
    pub fn end_overflow(&self) -> Option<f64> {
        self.borrow().and_then(|inner| inner.end_overflow())
    }

    /// See [`PortalList::visible_items()`].
    pub fn visible_items(&self) -> usize {
        let Some(inner) = self.borrow() else { return 0 };
        inner.visible_items()
    }

    /// Returns whether this PortalList was scrolling when the most recent finger hit occurred.
    pub fn was_scrolling(&self) -> bool {
        self.borrow().is_some_and(|inner| inner.was_scrolling)
    }

    /// Returns whether the given `actions` contain an action indicating that this PortalList was scrolled.
    pub fn scrolled(&self, actions: &Actions) -> bool {
        if let PortalListAction::Scroll = actions.find_widget_action(self.widget_uid()).cast() {
            return true;
        }
        false
    }

    /// Returns the current scroll offset of this PortalList.
    ///
    /// See [`PortalListRef::set_first_id_and_scroll()`] for more information.
    pub fn scroll_position(&self) -> f64 {
        let Some(inner) = self.borrow_mut() else { return 0.0 };
        inner.first_scroll
    }
    
    /// See [`PortalList::item()`].
    pub fn item(&self, cx: &mut Cx, entry_id: usize, template: LiveId) -> WidgetRef {
        if let Some(mut inner) = self.borrow_mut(){
            inner.item(cx, entry_id, template)
        }
        else{
            WidgetRef::empty()
        }
    }

    /// See [`PortalList::item_with_existed()`].
    pub fn item_with_existed(&self, cx: &mut Cx, entry_id: usize, template: LiveId) -> (WidgetRef, bool) {
        if let Some(mut inner) = self.borrow_mut(){
            inner.item_with_existed(cx, entry_id, template)
        }
        else{
            (WidgetRef::empty(), false)
        }
    }

    pub fn scroll_selection(&self, cx: &mut Cx, delta: f64) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.scroll_selection(cx, delta);
        }
    }

    /// See [`PortalList::get_item()`].
    pub fn get_item(&self, entry_id: usize) -> Option<(LiveId, WidgetRef)> {
        let Some(inner) = self.borrow() else { return None };
        inner.get_item(entry_id)
    }

    /// Offer input to items at a screen point in layout order until consumed.
    /// The item still owns exact clipping and nested hit testing.
    pub fn any_item_at(&self, cx: &mut Cx, abs: DVec2, mut consume: impl FnMut(&mut Cx, &WidgetRef) -> bool) -> bool {
        let Some(inner) = self.borrow() else { return false };
        inner.slots_at(cx, abs).iter().any(|row| {
            inner.items.get(&row.index).is_some_and(|item| consume(cx, &item.widget))
        })
    }
    
    pub fn position_of_item(&self, cx:&Cx, entry_id: usize) -> Option<f64>{
        let Some(inner) = self.borrow() else { return None };
        inner.position_of_item(cx, entry_id)
    }
    
    pub fn items_with_actions(&self, actions: &Actions) -> ItemsWithActions {
        let mut set = Vec::new();
        self.items_with_actions_vec(actions, &mut set);
        set
    }
    
    fn items_with_actions_vec(&self, actions: &Actions, set: &mut ItemsWithActions) {
        let uid = self.widget_uid();
        if let Some(inner) = self.borrow() {
            for action in actions {
                if let Some(action) = action.as_widget_action(){
                    if let Some(group) = &action.group{
                        if group.group_uid == uid{
                            for (item_id, item) in inner.items.iter() {
                                if group.item_uid == item.widget.widget_uid(){
                                    set.push((*item_id, item.widget.clone()))
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    
    pub fn any_items_with_actions(&self, actions: &Actions)->bool {
        let uid = self.widget_uid();
        for action in actions {
            if let Some(action) = action.as_widget_action(){
                if let Some(group) = &action.group{
                    if group.group_uid == uid{
                        return true
                    }
                }
            }
        }
        false
    }

    /// Initiates a smooth scrolling animation to the specified target item in the list.
    ///
    /// ## Arguments
    /// * `target_id`: The ID (index) of the item to scroll to.
    /// * `speed`: A positive floating-point value that controls the speed of the animation.
    ///    The `speed` will always be treated as an absolute value, with the direction of the scroll
    ///    (up or down) determined by whether `target_id` is above or below the current item.
    /// * `max_items_to_show`: The maximum number of items to show during the scrolling animation.
    ///    If `None`, the default value of 20 is used.
    ///
    /// ## Example
    /// ```rust,ignore
    /// // Scrolls to item 42 at speed 100.0, including at most 30 items in the scroll animation.
    /// smooth_scroll_to(&mut cx, 42, 100.0, Some(30));
    /// ```
    pub fn smooth_scroll_to(&self, cx: &mut Cx, target_id: usize, speed: f64, max_items_to_show: Option<usize>) {
        let Some(mut inner) = self.borrow_mut() else { return };
	inner.smooth_scroll_to(cx, target_id, speed, max_items_to_show);
    }

    /// Returns the ID of the item that is currently being smoothly scrolled to, if any.
    pub fn is_smooth_scrolling(&self) -> Option<usize> {
        let Some(inner) = self.borrow_mut() else { return None };
        if let ScrollState::ScrollingTo { target_id, .. } = inner.scroll_state {
            Some(target_id)
        } else {
            None
        }
    }

    /// Returns whether the given `actions` contain an action indicating that this PortalList completed
    /// a smooth scroll, reaching the target.
    pub fn smooth_scroll_reached(&self, actions: &Actions) -> bool {
        if let PortalListAction::SmoothScrollReached = actions.find_widget_action(self.widget_uid()).cast() {
            return true;
        }
        false
    }

    /// Trigger an scrolling animation to the end of the list
    ///
    /// ## Arguments
    /// * `speed`: This value controls how fast the scrolling animation is.
    ///    Note: This number should be large enough to reach the end, so it is important to
    ///    test the passed number. TODO provide a better implementation to ensure that the end
    ///    is always reached, no matter the speed value.
    /// * `max_items_to_show`: The maximum number of items to show during the scrolling animation.
    ///    If `None`, the default value of 20 is used.
    pub fn smooth_scroll_to_end(&self, cx: &mut Cx, speed: f64, max_items_to_show: Option<usize>) {
        let Some(mut inner) = self.borrow_mut() else { return };

	inner.smooth_scroll_to_end(cx, speed, max_items_to_show);
    }

    /// It indicates if we have items not displayed towards the end of the list (below)
    /// For instance, it is useful to show or hide a "jump to the most recent" button
    /// on a chat messages list
    pub fn further_items_bellow_exist(&self) -> bool {
        let Some(inner) = self.borrow() else { return false };
        !(inner.at_end || inner.not_filling_viewport)
    }
}

type ItemsWithActions = Vec<(usize, WidgetRef)>;

impl PortalListSet {
    pub fn set_first_id(&self, id: usize) {
        for list in self.iter() {
            list.set_first_id(id)
        }
    }
    
    
    pub fn items_with_actions(&self, actions: &Actions) -> ItemsWithActions {
        let mut set = Vec::new();
        for list in self.iter() {
            list.items_with_actions_vec(actions, &mut set)
        }
        set
    }
}

#[cfg(test)]
mod item_event_tests {
    use super::*;

    #[derive(Live, LiveHook, Widget)]
    pub struct InputRow {
        #[redraw] #[rust] area: Area,
        #[walk] walk: Walk,
        #[rust] outside: bool,
        #[rust] pending_frame: bool,
        #[rust] events: usize,
        #[rust] releases_outside: usize,
        #[rust] lost_focus: bool,
    }

    impl Widget for InputRow {
        fn area_events_only(&self) -> bool { !self.outside && !self.pending_frame }

        fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
            self.events += 1;
            if matches!(event, Event::NextFrame(_)) {
                self.pending_frame = false;
            }
            match event.hits(cx, self.area) {
                Hit::FingerScroll(_) => self.pending_frame = true,
                Hit::FingerUp(up) if !up.is_over => self.releases_outside += 1,
                Hit::KeyFocusLost(_) => self.lost_focus = true,
                _ => {}
            }
        }
    }

    fn with_rows(test: impl FnOnce(&mut Cx, &mut PortalList)) {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut list = PortalList::new(&mut cx);
        list.route_item_events = true;
        list.vec_index = Vec2Index::Y;
        let pass = Pass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(300.0, 300.0));
        let mut layer = DrawList2d::new(&mut cx);
        {
            let draw_event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &draw_event);
            draw.begin_pass(&pass, Some(1.0));
            layer.begin_always(&mut draw);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass_sized_turtle(Layout::default());
            let viewport = Rect { pos: dvec2(10.0, 20.0), size: dvec2(100.0, 90.0) };
            cx.begin_turtle(Walk::abs_rect(viewport), Layout::default());
            for index in 0..4 {
                let mut row = InputRow::new(&mut cx);
                row.outside = index == 3;
                let shift = 10.0 + index as f64 * 20.0;
                let size = dvec2(100.0, 20.0);
                let rect = Rect { pos: viewport.pos + dvec2(0.0, shift), size };
                cx.walk_turtle_with_area(&mut row.area, Walk::abs_rect(rect));
                list.draw_align_list.push(AlignItem {
                    align_range: cx.get_turtle_align_range(), shift, size, index,
                });
                list.items.insert(index, WidgetItem {
                    widget: WidgetRef::new_with_inner(Box::new(row)),
                    ..Default::default()
                });
            }
            cx.end_turtle_with_area(&mut list.area);
            cx.end_pass_sized_turtle();
            layer.end(&mut cx);
            cx.end_pass(&pass);
        }
        list.index_item_events(&cx);
        test(&mut cx, &mut list);
    }

    fn dispatch(cx: &mut Cx, list: &mut PortalList, event: Event) {
        list.dispatch_items(cx, &event, &mut Scope::empty(), list.widget_uid());
    }

    fn motion(y: f64) -> Event {
        Event::MouseMove(MouseMoveEvent {
            abs: dvec2(15.0, y), window_id: WindowId(0, 0), modifiers: KeyModifiers::default(),
            time: 0.0, handled: Default::default(),
        })
    }

    fn counts(list: &PortalList) -> [usize; 4] {
        std::array::from_fn(|i| list.items[i].widget.borrow::<InputRow>().unwrap().events)
    }

    #[test]
    fn moves_visit_entering_and_departing_rows_once_and_keep_outside_listeners() {
        with_rows(|cx, list| {
            dispatch(cx, list, Event::Signal);
            assert_eq!(counts(list), [0, 0, 0, 1]);
            dispatch(cx, list, motion(40.0));
            dispatch(cx, list, motion(41.0));
            assert_eq!(counts(list), [2, 0, 0, 3]);
            list.index_item_events(cx);
            dispatch(cx, list, motion(80.0));
            assert_eq!(counts(list), [3, 0, 1, 4]);
            dispatch(cx, list, motion(250.0));
            dispatch(cx, list, motion(260.0));
            assert_eq!(counts(list), [3, 0, 2, 6]);
        });
    }

    #[test]
    fn inner_scroll_can_subscribe_to_frames_until_motion_ends_without_redrawing() {
        with_rows(|cx, list| {
            dispatch(cx, list, Event::Scroll(makepad_draw::event::ScrollEvent {
                abs: dvec2(15.0, 60.0), scroll: dvec2(1.0, 0.0), window_id: WindowId(0, 0),
                modifiers: KeyModifiers::default(), time: 0.0, is_mouse: true,
                handled_x: Default::default(), handled_y: Default::default(),
            }));
            for frame in 1..=2 {
                dispatch(cx, list, Event::NextFrame(NextFrameEvent {
                    frame, time: frame as f64, set: Default::default(),
                }));
            }
            assert_eq!(counts(list), [0, 2, 0, 3]);
        });
    }

    #[test]
    fn capture_survives_reindex_and_programmatic_focus_loss_reaches_an_idle_row() {
        with_rows(|cx, list| {
            dispatch(cx, list, Event::MouseDown(MouseDownEvent {
                abs: dvec2(15.0, 60.0), button: MouseButton::PRIMARY, window_id: WindowId(0, 0),
                modifiers: KeyModifiers::default(), time: 0.0, handled: Default::default(),
            }));
            list.index_item_events(cx);
            dispatch(cx, list, Event::MouseUp(MouseUpEvent {
                abs: dvec2(15.0, 280.0), button: MouseButton::PRIMARY, window_id: WindowId(0, 0),
                modifiers: KeyModifiers::default(), time: 0.1,
            }));
            assert_eq!(list.items[1].widget.borrow::<InputRow>().unwrap().releases_outside, 1);
            let prev = list.items[2].widget.area();
            dispatch(cx, list, Event::KeyFocus(KeyFocusEvent { prev, focus: Area::Empty }));
            assert!(list.items[2].widget.borrow::<InputRow>().unwrap().lost_focus);
            assert_eq!(counts(list)[0], 0);
        });
    }
}

#[cfg(test)]
mod scroll_anchor_tests {
    use super::*;

    #[test]
    fn filtering_keeps_valid_reader_offsets_and_discards_removed_ones() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut list = PortalList::new(&mut cx);
        list.set_item_range(&mut cx, 0, 100);
        list.first_id = 70;
        list.first_scroll = -27.0;
        list.set_item_range(&mut cx, 0, 71);
        assert_eq!((list.first_id, list.first_scroll), (70, -27.0));
        list.set_item_range(&mut cx, 0, 70);
        assert_eq!((list.first_id, list.first_scroll), (69, 0.0));

        // The picker's no-match state is a single row.
        list.first_scroll = -15.0;
        list.set_item_range(&mut cx, 0, 1);
        assert_eq!((list.first_id, list.first_scroll), (0, 0.0));
        list.first_scroll = -8.0;
        list.set_item_range(&mut cx, 0, 0);
        list.set_item_range(&mut cx, 0, 100);
        assert_eq!((list.first_id, list.first_scroll), (0, 0.0));
    }

    #[test]
    fn moving_range_start_and_repopulating_an_empty_range_rebase_the_anchor() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut list = PortalList::new(&mut cx);
        list.set_item_range(&mut cx, 10, 40);
        list.first_scroll = -18.0;
        list.set_item_range(&mut cx, 20, 40);
        assert_eq!((list.first_id, list.first_scroll), (20, 0.0));
        list.set_item_range(&mut cx, 40, 40);
        assert_eq!((list.first_id, list.first_scroll), (40, 0.0));
        list.set_item_range(&mut cx, 25, 60);
        assert_eq!((list.first_id, list.first_scroll), (25, 0.0));

        list.tail_range = true;
        list.set_item_range(&mut cx, 25, 25);
        assert_eq!((list.first_id, list.first_scroll), (25, 0.0));
        list.set_item_range(&mut cx, 25, 60);
        assert_eq!((list.first_id, list.first_scroll), (59, 0.0));
    }

    #[test]
    fn dragging_to_bottom_measures_the_last_row_even_after_short_rows() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        crate::live_design(&mut cx);
        PortalList::register_main_module(&mut cx);
        cx.live_expand();
        let mut list = PortalList::new_local(&mut cx);
        list.auto_tail = true;
        let pass = Pass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(300.0, 300.0));
        let mut layer = DrawList2d::new(&mut cx);
        let mut paint = |cx: &mut Cx, list: &mut PortalList| {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            draw.begin_pass(&pass, Some(1.0));
            layer.begin_always(&mut draw);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass_sized_turtle(Layout::default());
            let mut last_top = None;
            while list.draw_walk(&mut cx, &mut Scope::empty(), Walk::fill()).is_step() {
                list.set_item_range(&mut cx, 200, 300);
                list.begin_measurement();
                while let Some(index) = list.next_visible_item(&mut cx) {
                    if index < 300 {
                        cx.walk_turtle(Walk {
                            height: Size::Fixed(if index < 295 { 20.0 } else { 600.0 }),
                            ..Walk::fill()
                        });
                    }
                }
                while let Some((index, walk, viewport)) = list.next_final_item(&mut cx) {
                    if index == 299 {
                        last_top = Some(walk.abs_pos.unwrap().y - viewport.pos.y);
                    }
                }
            }
            cx.end_pass_sized_turtle();
            layer.end(&mut cx);
            cx.end_pass(&pass);
            last_top
        };

        assert_eq!(paint(&mut cx, &mut list), None);
        let window_id = WindowId(0, 0);
        let button = MouseButton::PRIMARY;
        cx.fingers.first_mouse_button = Some((button, window_id));
        let mut scope = Scope::empty();
        list.handle_event(&mut cx, &Event::MouseDown(MouseDownEvent {
            abs: dvec2(290.0, 10.0), button, window_id, modifiers: Default::default(),
            time: 1.0, handled: Default::default(),
        }), &mut scope);
        let drag = |y| Event::MouseMove(MouseMoveEvent {
            abs: dvec2(290.0, y), window_id, modifiers: Default::default(),
            time: 1.1, handled: Default::default(),
        });
        list.handle_event(&mut cx, &drag(245.0), &mut scope);
        assert_eq!(paint(&mut cx, &mut list), None);
        assert!(list.first_id > 200 && !list.is_at_end());
        list.handle_event(&mut cx, &drag(295.0), &mut scope);
        assert_eq!(paint(&mut cx, &mut list), Some(-300.0));
        assert!(list.is_at_end());
        assert_eq!(list.end_overflow(), Some(0.0));
    }

    #[test]
    fn content_anchor_excludes_header_and_keeps_pending_drag_offset() {
        let rows = [(0, 48.0), (1, 170.0), (2, 35.0), (3, 420.0)];
        assert_eq!(measured_scroll_anchor(0, 12.0, 1, 4, &rows, |r| *r), Some((1, 60.0)));
        assert_eq!(measured_scroll_anchor(1, -195.0, 1, 4, &rows, |r| *r), Some((2, -25.0)));
        assert_eq!(measured_scroll_anchor(3, 65.0, 1, 4, &rows, |r| *r), Some((1, -140.0)));
    }

    #[test]
    fn content_anchor_keeps_unmeasured_scroll_distance_and_ignores_end_padding() {
        let rows = [(3, 120.0), (4, 75.0), (5, 0.0)];
        assert_eq!(measured_scroll_anchor(3, -300.0, 1, 5, &rows, |r| *r), Some((4, -180.0)));
        assert_eq!(measured_scroll_anchor(8, -23.0, 1, 12, &rows, |r| *r), Some((8, -23.0)));
        assert_eq!(measured_scroll_anchor(0, 0.0, 1, 5, &[], |r: &(usize, f64)| *r), None);
    }

    #[test]
    fn final_tail_alignment_uses_current_giant_row_height() {
        assert_eq!(final_alignment(Some(40_000.0), 600.0, true), (-39_400.0, true));
        // Completed asynchronous snapshots may grow or shrink this frame.
        assert_eq!(final_alignment(Some(50_000.0), 600.0, true), (-49_400.0, true));
        assert_eq!(final_alignment(Some(900.0), 600.0, true), (-300.0, true));
    }

    #[test]
    fn final_alignment_preserves_reader_position() {
        assert_eq!(final_alignment(Some(40_000.0), 600.0, false), (0.0, false));
        assert_eq!(final_alignment(Some(580.0), 600.0, false), (20.0, true));
        assert_eq!(final_alignment(None, 600.0, true), (0.0, false));
    }

    #[test]
    fn fitting_rows_return_to_the_top_after_being_scrolled() {
        // 180px of rows in a 600px viewport, left 50px above or 80px below the top.
        assert_eq!(fitting_shift(-50.0, Some(130.0), 600.0, true), 50.0);
        assert_eq!(fitting_shift(80.0, Some(260.0), 600.0, true), -80.0);
    }

    #[test]
    fn fitting_rows_return_to_the_bottom_after_being_scrolled() {
        // 180px of rows in a 600px viewport, left at the top or 80px down.
        assert_eq!(fitting_shift(0.0, Some(180.0), 600.0, false), 420.0);
        assert_eq!(fitting_shift(80.0, Some(260.0), 600.0, false), 340.0);
    }

    #[test]
    fn rows_fit_when_all_are_laid_out_within_the_viewport() {
        // (index, size); row 3 is padding past the range.
        let rows = [(0, 200.0), (1, 200.0), (2, 200.0), (3, 50.0)];
        assert!(rows_fit(&rows, 0, 3, 600.0, |r| *r));
        assert!(!rows_fit(&rows, 0, 3, 599.0, |r| *r));
    }

    #[test]
    fn rows_under_a_pull_down_do_not_fit_while_later_rows_are_not_laid_out() {
        // Pulled 80px down, only rows 0 and 1 of 10 are laid out.
        let rows = [(0, 200.0), (1, 200.0)];
        assert!(!rows_fit(&rows, 0, 10, 600.0, |r| *r));
    }

    #[test]
    fn end_overflow_measures_the_last_row_and_ignores_end_padding() {
        // (index, final position, size) in a 600 high viewport; row 5 is padding past the range.
        let rows = [(3, -200.0, 500.0), (4, 300.0, 320.0), (5, 620.0, 0.0)];
        assert_eq!(end_overflow(&rows, 5, 600.0, |r| *r), Some(20.0));
        assert_eq!(end_overflow(&rows[..2], 5, 640.0, |r| *r), Some(0.0));
        // The last row is below the laid-out rows: the distance is unknown, not zero.
        assert_eq!(end_overflow(&rows, 9, 600.0, |r| *r), None);
    }
}

#[cfg(test)]
mod pulldown_tests {
    use super::*;

    #[test]
    fn cupertino_pull_resists_outward_motion_but_allows_reversal() {
        let (limit, _) = pulldown_style(StyleFamily::Cupertino, None).unwrap();
        let pull = top_scroll_offset(-10.0, 30.0, limit, StyleFamily::Cupertino);
        assert!(pull > 0.0 && pull < 20.0);
        let further = top_scroll_offset(pull, 20.0, limit, StyleFamily::Cupertino);
        assert!(further > pull && further - pull < pull);
        let reversed = top_scroll_offset(pull, -pull - 6.0, limit, StyleFamily::Cupertino);
        assert!((reversed + 6.0).abs() < 1e-12);
        assert_eq!(
            top_scroll_offset(-10.0, 30.0, 0.0, StyleFamily::Material),
            0.0
        );
    }

    #[test]
    fn pulldown_reaches_rest_and_stops_requesting_frames() {
        for family in [StyleFamily::Cupertino, StyleFamily::Desktop] {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let mut list = PortalList::new(&mut cx);
            let (limit, spec) = pulldown_style(family, Some(48.0)).unwrap();
            list.first_scroll = limit;
            list.was_scrolling = true;
            assert!(list.start_pulldown(&mut cx, spec));

            for time in [10.0, 10.12, 12.0] {
                let ScrollState::Pulldown { next_frame, .. } = &list.scroll_state else {
                    panic!("pulldown stopped before reaching rest");
                };
                let wake = Event::NextFrame(NextFrameEvent {
                    frame: 0,
                    time,
                    set: [*next_frame].into(),
                });
                assert_eq!(list.advance_pulldown(&mut cx, &wake), time > 10.0);
                if time == 10.12 {
                    assert!(list.first_scroll > 0.0 && list.first_scroll < limit);
                }
                if time == 12.0 {
                    assert!(!list.advance_pulldown(&mut cx, &wake));
                }
            }
            assert_eq!(list.first_scroll, 0.0);
            assert!(!list.was_scrolling);
            assert!(matches!(list.scroll_state, ScrollState::Stopped));
        }
    }
}
