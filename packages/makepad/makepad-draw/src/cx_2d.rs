use {
    std::{
        ops::Deref,
        ops::DerefMut,
    },
    crate::{
        cx_draw::CxDraw,
        makepad_math::{DVec2, Rect, Vec2Index},
        makepad_platform::{Cx, DrawEvent, DrawListId},
        draw_list_2d::DrawList2d,
        turtle::{Turtle, TurtleWalk, Walk, AlignEntry},
    },
};

// One empty set per Cx, shared by successive windows and frames. Check out the
// vectors rather than borrowing the globals table for the duration of a draw.
#[derive(Default)]
struct LayoutScratch {
    turtles: Vec<Turtle>,
    turtle_walks: Vec<TurtleWalk>,
    turtle_clips: Vec<(DVec2, DVec2)>,
    align_list: Vec<AlignEntry>,
}

pub struct Cx2d<'a, 'b> {
    pub cx: &'b mut CxDraw<'a>,
    pub (crate) overlay_id: Option<DrawListId>,
    
    pub (crate) turtles: Vec<Turtle>,
    pub (crate) turtle_walks: Vec<TurtleWalk>,
    pub (crate) turtle_clips: Vec<(DVec2, DVec2)>,
    pub (crate) align_list: Vec<AlignEntry>,
}

impl<'a, 'b> Deref for Cx2d<'a,'b> {type Target = CxDraw<'a>; fn deref(&self) -> &Self::Target {self.cx}}
impl<'a, 'b> DerefMut for Cx2d<'a,'b> {fn deref_mut(&mut self) -> &mut Self::Target {self.cx}}

impl Drop for Cx2d<'_, '_> {
    fn drop(&mut self) {
        // Discard only the stack that outgrew its budget. In particular, never
        // carry alignment entries (which refer to this frame's areas) forward.
        fn recycle<T>(stack: &mut Vec<T>, limit: usize) -> Vec<T> {
            if stack.capacity() > limit {
                return Vec::new();
            }
            stack.clear();
            std::mem::take(stack)
        }
        *self.cx.get_global::<LayoutScratch>() = LayoutScratch {
            turtles: recycle(&mut self.turtles, 256),
            turtle_walks: recycle(&mut self.turtle_walks, 4096),
            turtle_clips: recycle(&mut self.turtle_clips, 256),
            align_list: recycle(&mut self.align_list, 16384),
        };
    }
}

impl DrawList2d {
    /// A window starts outside any turtle. Peek without consuming a missed
    /// full redraw; only the actual draw can acknowledge it.
    pub fn will_redraw_window(&self, cx: &Cx, event: &DrawEvent) -> bool {
        self.needs_redraw_at(cx, event, Rect::default())
    }

    fn needs_redraw_at(&self, cx: &Cx, event: &DrawEvent, rect: Rect) -> bool {
        self.redraw_all_generation != cx.redraw_all_generation
            || self.dirty_check_rect != rect
            || event.draw_list_will_redraw(cx, self.draw_list.id())
    }
}

impl<'a, 'b> Cx2d<'a, 'b> {
    pub fn new(cx: &'b mut CxDraw<'a>)->Self{
        let scratch = std::mem::take(cx.global::<LayoutScratch>());
        Self {
            overlay_id: None,
            cx,
            turtle_clips: scratch.turtle_clips,
            turtle_walks: scratch.turtle_walks,
            turtles: scratch.turtles,
            align_list: scratch.align_list,
        }
    }

    pub fn will_redraw(&self, draw_list_2d: &mut DrawList2d, walk: Walk) -> bool {
        let rect = self.peek_walk_turtle(walk);
        if !draw_list_2d.needs_redraw_at(self, self.draw_event, rect) {
            return false;
        }
        draw_list_2d.redraw_all_generation = self.redraw_all_generation;
        draw_list_2d.dirty_check_rect = rect;
        true
    }
        
    pub fn will_redraw_check_axis(&self, draw_list_2d: &mut DrawList2d, size:f64, axis:Vec2Index) -> bool {
        // ok so we need to check if our turtle position has changed since last time.
        // if it did, we redraw
        let missed = self.missed_redraw_all(draw_list_2d);
        if draw_list_2d.dirty_check_rect.size.index(axis) != size {
            draw_list_2d.dirty_check_rect.size.set_index(axis, size);
            return true;
        }
        missed || self.draw_event.draw_list_will_redraw(self, draw_list_2d.draw_list.id())
    }

    /// A `redraw_all` happened since the list was last checked: it was not drawn in
    /// that frame (hidden behind a page or in a background tab) and its retained
    /// content may predate a theme, font or language change.
    fn missed_redraw_all(&self, draw_list_2d: &mut DrawList2d) -> bool {
        let generation = self.redraw_all_generation;
        std::mem::replace(&mut draw_list_2d.redraw_all_generation, generation) != generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{dvec2, Layout, LiveNew};

    #[test]
    fn next_window_gets_empty_stacks_without_retaining_a_depth_spike() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let event = DrawEvent::default();
        let aligned = {
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut first = Cx2d::new(&mut draw);
            first.begin_sized_turtle(dvec2(200.0, 100.0), Layout::default());
            first.walk_turtle(Walk::fixed(20.0, 10.0));
            first.end_pass_sized_turtle();
            first.turtle_clips.reserve(1024);
            first.align_list.as_ptr()
        };
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut second = Cx2d::new(&mut draw);
        assert_eq!(second.align_list.as_ptr(), aligned);
        assert!(second.align_list.is_empty());
        assert!(second.turtle_clips.capacity() < 1024);
        second.begin_sized_turtle(dvec2(50.0, 80.0), Layout::default());
        assert_eq!(second.walk_turtle(Walk::fill()).size, dvec2(50.0, 80.0));
        second.end_pass_sized_turtle();
    }

    #[test]
    fn window_preflight_keeps_missed_full_redraw_pending_until_drawn() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut list = DrawList2d::new(&mut cx);
        let other = DrawList2d::new(&mut cx);
        cx.redraw_list(other.id());
        let event = std::mem::take(&mut cx.new_draw_event);
        assert!(!list.will_redraw_window(&cx, &event));
        assert!(other.will_redraw_window(&cx, &event));
        cx.redraw_all();
        assert!(list.will_redraw_window(&cx, &event));
        let mut draw = CxDraw::new(&mut cx, &event);
        let cx = Cx2d::new(&mut draw);
        assert!(cx.will_redraw(&mut list, Walk::default()));
        assert!(!list.will_redraw_window(&cx, &event));
    }
}