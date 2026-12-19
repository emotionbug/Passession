//! PSESS: the pointer shows the shape of what is under it.
//!
//! Widgets ask for a shape with `Cx::set_cursor`, mostly when the pointer enters them, and
//! upstream Makepad keeps whatever was asked last. Leaving a link for a region that asks
//! for nothing kept the hand, and content that changed under a still pointer kept the old
//! shape until the next move. Two rules make a missing request harmless:
//!
//! - A mouse move that hands the hover to another area (or to none) shows the default
//!   arrow unless something asked for a shape while it was dispatched. While the same area
//!   stays hovered, its shape stays, so a widget may set it on `FingerHoverIn` alone.
//! - After a button is released, a key changes the view or the view scrolls, the frames
//!   drawn next re-test the hover at the pointer's last position as if it had moved.
//!   The first test is unconditional; later draws can reuse it for an untouched window.
//!   `Cx::refresh_hover` asks for the same after a change outside the input event loop.
//!
//! While a button is held, the pressed widget owns the shape and nothing is resolved.

use {
    std::time::{Duration, Instant},
    crate::{
        cx::Cx,
        cursor::MouseCursor,
        draw_list::DrawListId,
        event::{Event, KeyModifiers, MouseMoveEvent},
        makepad_live_id::{live_id, LiveId},
        makepad_math::DVec2,
        window::WindowId,
    },
};

/// How long after a release or scroll changed frames re-test the hover; covers
/// closing popups and scroll animations that settle over several frames.
const REHOVER_WINDOW: Duration = Duration::from_millis(300);

#[derive(Default)]
pub(crate) struct CxPointer {
    /// `Cx::set_cursor` was called while the current pointer event was dispatched.
    pub(crate) requested: bool,
    /// The mouse's last position inside a window, until it leaves.
    last: Option<LastPointer>,
    /// Re-test the hover after the next drawn frame.
    rehover: bool,
    /// Frames that start before this instant re-test the hover if needed.
    rehover_until: Option<Instant>,
    tested: Option<HoverFrame>,
}

#[derive(Clone, Copy)]
struct HoverFrame {
    root: DrawListId,
    redraw_id: u64,
    size: DVec2,
    epoch: u64,
}

#[derive(Clone, Copy)]
struct LastPointer {
    window_id: WindowId,
    abs: DVec2,
    modifiers: KeyModifiers,
    time: f64,
}

impl Cx {
    /// Asks the frames drawn next to re-test the hover under a still pointer.
    pub fn refresh_hover(&mut self) {
        self.pointer.rehover = true;
    }

    pub(crate) fn pointer_event_starting(&mut self, event: &Event) {
        let last = match event {
            Event::MouseMove(e) => {
                self.pointer.requested = false;
                // A real move re-tests the hover itself.
                self.pointer.rehover = false;
                self.pointer.tested = self.pointer.rehover_until
                    .and_then(|_| self.hover_frame(e.window_id));
                Some((e.window_id, e.abs, e.modifiers, e.time))
            }
            Event::MouseDown(e) => Some((e.window_id, e.abs, e.modifiers, e.time)),
            Event::MouseUp(e) => Some((e.window_id, e.abs, e.modifiers, e.time)),
            Event::Scroll(e) => Some((e.window_id, e.abs, e.modifiers, e.time)),
            Event::MouseLeave(_) => {
                self.pointer.last = None;
                return;
            }
            _ => return,
        };
        if let Some((window_id, abs, modifiers, time)) = last {
            if !matches!(event, Event::MouseMove(_)) {
                self.pointer.tested = None;
            }
            self.pointer.last = Some(LastPointer { window_id, abs, modifiers, time });
        }
    }

    pub(crate) fn pointer_event_finished(&mut self, event: &Event) {
        match event {
            Event::MouseMove(e) if self.fingers.first_mouse_button.is_none() => {
                // `handled` holds the area that claimed this move's hover; the hover
                // area itself still names the previous one until the platform cycles it.
                let hovered = e.handled.get();
                let previous = self.fingers.find_hover_area(live_id!(mouse).into());
                if !self.pointer.requested && hovered != previous {
                    self.set_cursor(MouseCursor::Default);
                }
            }
            Event::MouseUp(_) | Event::Scroll(_) | Event::KeyDown(_) | Event::KeyUp(_) => {
                self.pointer.rehover = true;
                self.pointer.rehover_until = Some(Instant::now() + REHOVER_WINDOW);
            }
            _ => {}
        }
    }

    fn hover_frame(&self, window_id: WindowId) -> Option<HoverFrame> {
        if !self.windows.is_created(window_id) || !self.fingers.unrestricted_hover()
            || self.keyboard.text_actions.is_some()
        {
            return None;
        }
        let window = &self.windows[window_id];
        let root = self.passes.checked_index(window.main_pass_id?)?.main_draw_list_id?;
        Some(HoverFrame {
            root,
            redraw_id: self.draw_lists.checked_index(root)?.redraw_id,
            size: window.window_geom.inner_size,
            epoch: self.draw_lists.mutation_epoch(),
        })
    }

    fn reuse_hover(&mut self, window_id: WindowId) -> bool {
        let Some(old) = self.pointer.tested else { return false };
        let Some(new) = self.hover_frame(window_id) else { return false };
        // A widget can redraw its own hit map inside an unchanged Area. And a
        // retained child or overlay can move under the pointer without changing
        // the root's redraw id. Only ignore writes known to be in other windows.
        if old.root != new.root || old.redraw_id != new.redraw_id || old.size != new.size {
            return false;
        }
        let untouched = self.draw_lists.mutations_since(old.epoch).is_some_and(|mut lists| {
            lists.all(|id| {
                self.draw_lists.checked_index(id)
                    .and_then(|list| list.pass_id)
                    .and_then(|pass| self.get_pass_window_id(pass))
                    .is_some_and(|owner| owner != window_id)
            })
        });
        if untouched {
            self.pointer.tested = Some(new);
        }
        untouched
    }

    /// Called once a frame is drawn; `started` is when drawing began.
    pub(crate) fn rehover_after_draw(&mut self, started: Instant) {
        if self.pointer.rehover_until.is_some_and(|until| started >= until) {
            self.pointer.rehover_until = None;
            self.pointer.tested = None;
        }
        if self.fingers.first_mouse_button.is_some() {
            return;
        }
        let forced = std::mem::take(&mut self.pointer.rehover);
        if !forced && self.pointer.rehover_until.is_none() {
            return;
        }
        let Some(last) = self.pointer.last else { return };
        // A release outside the window (the press grabbed the pointer) has nothing to hover.
        let size = self.windows.is_created(last.window_id)
            .then(|| self.windows[last.window_id].window_geom.inner_size);
        if !size.is_some_and(|size| {
            last.abs.x >= 0.0 && last.abs.y >= 0.0 && last.abs.x < size.x && last.abs.y < size.y
        }) {
            return;
        }
        if !forced && self.reuse_hover(last.window_id) {
            return;
        }
        if let Some(trace) = &self.frame_trace {
            trace.synthetic_hover();
        }
        self.call_event_handler(&Event::MouseMove(MouseMoveEvent {
            abs: last.abs,
            window_id: last.window_id,
            modifiers: last.modifiers,
            time: last.time,
            handled: Default::default(),
        }));
        let mouse = live_id!(mouse).into();
        self.fingers.cycle_hover_area(mouse);
        self.fingers.switch_captures();
    }
}

#[cfg(test)]
mod tests {
    use {
        std::{cell::{Cell, RefCell}, rc::Rc},
        crate::{
            area::{Area, RectArea},
            cx_api::CxOsOp,
            draw_list::{CxRectArea, DrawList},
            event::{Hit, MouseButton, MouseUpEvent, ScrollEvent},
            makepad_math::{dvec2, Rect},
            pass::Pass,
            live_traits::LiveNew,
            window::WindowHandle,
        },
        super::*,
    };

    /// The areas under the pointer, each with the shape it asks for on hover-in.
    type Scene = Rc<RefCell<Vec<(Area, Option<MouseCursor>)>>>;

    fn app() -> (Cx, Scene, WindowHandle, DrawList) {
        let scene: Scene = Default::default();
        let widgets = scene.clone();
        let mut cx = Cx::new(Box::new(move |cx, event| {
            for (area, cursor) in widgets.borrow().iter() {
                if let (Hit::FingerHoverIn(_), Some(cursor)) = (event.hits(cx, *area), cursor) {
                    cx.set_cursor(*cursor);
                }
            }
        }));
        let window = WindowHandle::new(&mut cx);
        cx.windows[window.window_id()].is_created = true;
        cx.windows[window.window_id()].window_geom.inner_size = dvec2(100.0, 100.0);
        let list = cx.draw_lists.alloc();
        (cx, scene, window, list)
    }

    /// An area covering `x..x + 10` of the window's top row.
    fn area(cx: &mut Cx, list: &DrawList, x: f64) -> Area {
        let draw_list = &mut cx.draw_lists[list.id()];
        draw_list.rect_areas.push(CxRectArea {
            rect: Rect { pos: dvec2(x, 0.0), size: dvec2(10.0, 10.0) },
            draw_clip: (dvec2(-1e6, -1e6), dvec2(1e6, 1e6)),
        });
        Area::Rect(RectArea {
            draw_list_id: list.id(),
            rect_id: draw_list.rect_areas.len() - 1,
            redraw_id: draw_list.redraw_id,
        })
    }

    /// Dispatches a move the way the platform loops do.
    fn move_to(cx: &mut Cx, window: &WindowHandle, x: f64) {
        cx.call_event_handler(&Event::MouseMove(MouseMoveEvent {
            abs: dvec2(x, 5.0),
            window_id: window.window_id(),
            modifiers: Default::default(),
            time: 0.0,
            handled: Default::default(),
        }));
        cx.fingers.cycle_hover_area(live_id!(mouse).into());
    }

    /// The shape the platform is asked to show, consuming the request.
    fn shown(cx: &mut Cx) -> Option<MouseCursor> {
        let ops = std::mem::take(&mut cx.platform_ops);
        ops.into_iter().find_map(|op| match op {
            CxOsOp::SetCursor(cursor) => Some(cursor),
            _ => None,
        })
    }

    fn scroll(cx: &mut Cx, window: &WindowHandle) -> Instant {
        let started = Instant::now();
        cx.call_event_handler(&Event::Scroll(ScrollEvent {
            abs: dvec2(5.0, 5.0),
            scroll: dvec2(0.0, 10.0),
            window_id: window.window_id(),
            modifiers: Default::default(),
            time: 0.0,
            is_mouse: true,
            handled_x: Default::default(),
            handled_y: Default::default(),
        }));
        started
    }

    fn attach(cx: &mut Cx, window: &WindowHandle, list: &DrawList) -> Pass {
        let pass = Pass::new(cx);
        window.set_pass(cx, &pass);
        cx.passes[pass.pass_id()].main_draw_list_id = Some(list.id());
        cx.draw_lists[list.id()].pass_id = Some(pass.pass_id());
        pass
    }

    #[test]
    fn unrelated_frames_do_not_replay_moves_but_refresh_survives_capture() {
        let moves = Rc::new(Cell::new(0));
        let count = moves.clone();
        let mut cx = Cx::new(Box::new(move |_, event| {
            if matches!(event, Event::MouseMove(_)) {
                count.set(count.get() + 1);
            }
        }));
        let window = WindowHandle::new(&mut cx);
        cx.windows[window.window_id()].is_created = true;
        cx.windows[window.window_id()].window_geom.inner_size = dvec2(100.0, 100.0);
        let list = cx.draw_lists.alloc();
        let _pass = attach(&mut cx, &window, &list);
        let lock = area(&mut cx, &list, 0.0);
        let other = WindowHandle::new(&mut cx);
        let other_list = cx.draw_lists.alloc();
        let _other_pass = attach(&mut cx, &other, &other_list);

        let started = scroll(&mut cx, &window);
        cx.rehover_after_draw(started);
        assert_eq!(moves.get(), 1);
        cx.draw_lists[other_list.id()].clear_draw_items(2);
        cx.rehover_after_draw(started);
        cx.rehover_after_draw(started);
        assert_eq!(moves.get(), 1);

        cx.fingers.mouse_down(MouseButton::PRIMARY, window.window_id());
        cx.refresh_hover();
        cx.rehover_after_draw(started);
        assert_eq!(moves.get(), 1);
        cx.fingers.mouse_up(MouseButton::PRIMARY);
        cx.rehover_after_draw(started);
        assert_eq!(moves.get(), 2);
        cx.fingers.sweep_lock(lock);
        cx.rehover_after_draw(started);
        assert_eq!(moves.get(), 3);
        cx.fingers.sweep_unlock(lock);
        cx.rehover_after_draw(started);
        assert_eq!(moves.get(), 4);
    }

    #[test]
    fn retained_child_scrolling_under_a_still_pointer_retests_the_hover() {
        let (mut cx, scene, window, root) = app();
        let pass = attach(&mut cx, &window, &root);
        let child = cx.draw_lists.alloc();
        cx.draw_lists[child.id()].pass_id = Some(pass.pass_id());
        cx.draw_lists[child.id()].codeflow_parent_id = Some(root.id());
        let link = area(&mut cx, &child, 20.0);
        let input = area(&mut cx, &root, 0.0);
        scene.borrow_mut().extend([(link, Some(MouseCursor::Hand)), (input, Some(MouseCursor::Text))]);

        let started = scroll(&mut cx, &window);
        cx.rehover_after_draw(started);
        assert_eq!(shown(&mut cx), Some(MouseCursor::Text));
        cx.draw_lists[child.id()].rect_areas[0].rect.pos.x = 0.0;
        cx.rehover_after_draw(started);
        assert_eq!(shown(&mut cx), Some(MouseCursor::Hand));
    }

    #[test]
    fn leaving_a_link_for_a_region_that_asks_nothing_shows_the_arrow() {
        let (mut cx, scene, window, list) = app();
        let link = area(&mut cx, &list, 0.0);
        let text = area(&mut cx, &list, 20.0);
        scene.borrow_mut().extend([(link, Some(MouseCursor::Hand)), (text, None)]);
        move_to(&mut cx, &window, 5.0);
        assert_eq!(shown(&mut cx), Some(MouseCursor::Hand));
        move_to(&mut cx, &window, 25.0);
        assert_eq!(shown(&mut cx), Some(MouseCursor::Default));
    }

    #[test]
    fn leaving_a_link_for_empty_space_shows_the_arrow() {
        let (mut cx, scene, window, list) = app();
        let link = area(&mut cx, &list, 0.0);
        scene.borrow_mut().push((link, Some(MouseCursor::Hand)));
        move_to(&mut cx, &window, 5.0);
        shown(&mut cx);
        move_to(&mut cx, &window, 50.0);
        assert_eq!(shown(&mut cx), Some(MouseCursor::Default));
    }

    #[test]
    fn moving_within_a_link_keeps_the_shape_it_set_on_entry() {
        let (mut cx, scene, window, list) = app();
        let link = area(&mut cx, &list, 0.0);
        scene.borrow_mut().push((link, Some(MouseCursor::Hand)));
        move_to(&mut cx, &window, 2.0);
        shown(&mut cx);
        move_to(&mut cx, &window, 8.0);
        assert_eq!(shown(&mut cx), None);
    }

    #[test]
    fn popup_closed_by_a_click_shows_the_shape_under_the_still_pointer() {
        let (mut cx, scene, window, list) = app();
        let menu_item = area(&mut cx, &list, 0.0);
        let input_below = area(&mut cx, &list, 0.0);
        scene.borrow_mut().push((menu_item, Some(MouseCursor::Hand)));
        move_to(&mut cx, &window, 5.0);
        shown(&mut cx);

        cx.call_event_handler(&Event::MouseUp(MouseUpEvent {
            abs: dvec2(5.0, 5.0),
            button: MouseButton::PRIMARY,
            window_id: window.window_id(),
            modifiers: Default::default(),
            time: 0.0,
        }));
        cx.fingers.cycle_hover_area(live_id!(mouse).into());
        // The click closed the menu; the next frame draws the text input beneath it.
        *scene.borrow_mut() = vec![(input_below, Some(MouseCursor::Text))];
        cx.call_draw_event();
        assert_eq!(shown(&mut cx), Some(MouseCursor::Text));
    }

    #[test]
    fn escape_closing_a_popup_updates_the_still_pointer() {
        let (mut cx, scene, window, list) = app();
        let menu = area(&mut cx, &list, 0.0);
        let input = area(&mut cx, &list, 0.0);
        scene.borrow_mut().push((menu, Some(MouseCursor::Hand)));
        move_to(&mut cx, &window, 5.0);
        assert_eq!(shown(&mut cx), Some(MouseCursor::Hand));

        cx.call_window_event_handler(window.window_id(), &Event::KeyDown(crate::event::KeyEvent {
            key_code: crate::event::KeyCode::Escape,
            ..Default::default()
        }));
        *scene.borrow_mut() = vec![(input, Some(MouseCursor::Text))];
        cx.call_draw_event();
        assert_eq!(shown(&mut cx), Some(MouseCursor::Text));
    }
}
