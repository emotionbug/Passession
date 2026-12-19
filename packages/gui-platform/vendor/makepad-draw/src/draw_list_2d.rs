use {
    std::{
        ops::Deref,
        ops::DerefMut,
    },
    crate::{
        makepad_platform::*,
        nav::*,
        cx_2d::{Cx2d},
        cx_draw::CxDraw,
        turtle::{Walk,AlignEntry}
    }
};


pub trait DrawListExt{
    fn draw_list_id(&self) -> DrawListId;
    fn set_view_transform(&self, cx: &mut Cx, mat: &Mat4);
    fn begin_always(&mut self, cx: &mut CxDraw);
    fn begin_maybe(&mut self, cx: &mut CxDraw, will_redraw: bool) -> Redrawing ;
    fn end(&mut self, cx: &mut CxDraw) ;
    fn get_view_transform(&self, cx: &Cx) -> Mat4;
    #[track_caller]
    fn redraw(&self, cx: &mut Cx) ;
    #[track_caller]
    fn redraw_self_and_children(&self, cx: &mut Cx);
}

impl DrawListExt for DrawList{
    fn draw_list_id(&self) -> DrawListId {self.id()}
    fn set_view_transform(&self, cx: &mut Cx, mat: &Mat4) {
        cx.set_draw_list_transform(self.id(), mat);
    }
    
    fn begin_always(&mut self, cx: &mut CxDraw) {
        self.begin_maybe(cx, true).expect_redraw();
    }
    
    fn begin_maybe(&mut self, cx: &mut CxDraw, will_redraw: bool) -> Redrawing {
                
        // check if we have a pass id parent
        let pass_id = cx.pass_stack.last().unwrap().pass_id;
        let redraw_id = cx.cx.redraw_id;
                
        cx.draw_lists[self.id()].pass_id = Some(pass_id);
                
        let codeflow_parent_id = cx.draw_list_stack.last().cloned();
                
        let is_main_draw_list = if cx.passes[pass_id].main_draw_list_id.is_none() {
            cx.passes[pass_id].main_draw_list_id = Some(self.id());
            true
        }
        else{
            false
        };
                
        // find the parent draw list id
        if let Some(parent_id) = codeflow_parent_id {
            if !is_main_draw_list{
                let parent = &mut cx.cx.draw_lists[parent_id];
                parent.append_sub_list(redraw_id, self.id());
                                
                cx.nav_list_item_push(parent_id, NavItem::Child(self.id()));
            }
        }
                
        // set nesting draw list id for incremental repaint scanning
        cx.cx.draw_lists[self.id()].codeflow_parent_id = codeflow_parent_id;
        cx.cx.draw_lists[self.id()].codeflow_parent_redraw_id = redraw_id;
                
        // check redraw status
        if cx.cx.draw_lists[self.id()].draw_items.len() != 0 && !will_redraw {
            return Redrawing::no();
        }
                    
        if cx.passes[pass_id].main_draw_list_id.unwrap() == self.id() {
            cx.passes[pass_id].paint_dirty = true;
        }
                    
        cx.cx.draw_lists[self.id()].clear_draw_items(redraw_id);
                    
        cx.nav_list_clear(self.id());
                    
        cx.draw_list_stack.push(self.id());
                    
        Redrawing::yes()
    }
            
    fn end(&mut self, cx: &mut CxDraw) {
        let draw_list_id = cx.draw_list_stack.pop().unwrap();
        if draw_list_id != self.id() {
            panic!("Mismatch in drawlist id in view.end, check your begin/end pairs");
        }
        if cx.cx.draw_lists[draw_list_id].redraw_id != cx.cx.redraw_id {
            panic!("calling end on a view that didnt get begin called this redraw cycle");
        }
    }
            
    fn get_view_transform(&self, cx: &Cx) -> Mat4 {
        let cxview = &cx.draw_lists[self.id()];
        return cxview.draw_list_uniforms.view_transform
    }
            
    fn redraw(&self, cx: &mut Cx) {
        cx.redraw_list(self.id());
    }
            
    fn redraw_self_and_children(&self, cx: &mut Cx) {
        cx.redraw_list_and_children(self.id());
    }
}
 
#[derive(Debug)]
pub struct DrawList2d { // draw info per UI element
    pub (crate) draw_list: DrawList,
    pub (crate) dirty_check_rect: Rect,
    /// The `Cx::redraw_all_generation` this list was last checked under.
    pub (crate) redraw_all_generation: u64,
}

impl Deref for DrawList2d{type Target = DrawList; fn deref(&self) -> &Self::Target {&self.draw_list}}
impl DerefMut for DrawList2d{fn deref_mut(&mut self) -> &mut Self::Target {&mut self.draw_list}}


impl LiveHook for DrawList2d {}
impl LiveNew for DrawList2d {
    fn new(cx: &mut Cx) -> Self {
        let draw_list = cx.draw_lists.alloc();
        Self {
            dirty_check_rect: Default::default(),
            redraw_all_generation: 0,
            draw_list,
        }
    }
    
    fn live_type_info(_cx: &mut Cx) -> LiveTypeInfo {
        LiveTypeInfo {
            module_id: LiveModuleId::from_str(&module_path!()).unwrap(),
            live_type: LiveType::of::<Self>(),
            live_ignore: true,
            fields: Vec::new(),
            type_name: id_lut!(View)
        }
    }
}
impl LiveApply for DrawList2d {
    //fn type_id(&self) -> std::any::TypeId {std::any::TypeId::of::<Self>()}
    fn apply(&mut self, cx: &mut Cx, apply: &mut Apply, start_index: usize, nodes: &[LiveNode]) -> usize {
        
        if !nodes[start_index].value.is_structy_type() {
            cx.apply_error_wrong_type_for_struct(live_error_origin!(), start_index, nodes, live_id!(View));
            return nodes.skip_node(start_index);
        }
        cx.draw_lists[self.draw_list.id()].debug_id = nodes[start_index].id;
        let mut index = start_index + 1;
        loop {
            if nodes[index].value.is_close() {
                index += 1;
                break;
            }
            match nodes[index].id {
                live_id!(debug_id) => cx.draw_lists[self.draw_list.id()].debug_id = LiveNew::new_apply_mut_index(cx, apply, &mut index, nodes),
                _ => {
                    cx.apply_error_no_matching_field(live_error_origin!(), index, nodes);
                    index = nodes.skip_node(index);
                }
            }
        }
        return index;
    }
}

impl DrawList2d {
    pub fn begin_overlay_last(&mut self, cx: &mut Cx2d) {
        self.begin_overlay_last_ranked(cx, OverlayRank::Pane)
    }

    pub fn begin_overlay_last_ranked(&mut self, cx: &mut Cx2d, rank: OverlayRank) {
        self.begin_overlay_inner(cx, true, rank)
    }
    
    pub fn begin_overlay_reuse(&mut self, cx: &mut Cx2d) {
        self.begin_overlay_inner(cx, false, OverlayRank::Pane)
    }
    
    fn begin_overlay_inner(&mut self, cx: &mut Cx2d, always_last: bool, rank: OverlayRank) {
        let pass_id = cx.pass_stack.last().unwrap().pass_id;
        let redraw_id = cx.cx.redraw_id;
        
        cx.draw_lists[self.draw_list.id()].pass_id = Some(pass_id);
        
        let codeflow_parent_id = cx.draw_list_stack.last().cloned().unwrap();
        
        let overlay_id = cx.overlay_id.unwrap();
        if always_last{
            cx.draw_lists[overlay_id].store_sub_list_last(redraw_id, self.draw_list.id());
        }
        else{
            cx.draw_lists[overlay_id].store_sub_list(redraw_id, self.draw_list.id());
        }
        
        cx.nav_list_item_push(codeflow_parent_id, NavItem::Child(self.draw_list.id()));
        
        cx.cx.draw_lists[self.draw_list.id()].codeflow_parent_id = Some(codeflow_parent_id);
        cx.cx.draw_lists[self.draw_list.id()].codeflow_parent_redraw_id = redraw_id;
        cx.cx.draw_lists[self.draw_list.id()].overlay_rank = rank;
        if cx.passes[pass_id].main_draw_list_id.unwrap() == self.draw_list.id() {
            cx.passes[pass_id].paint_dirty = true;
        }
        
        cx.cx.draw_lists[self.draw_list.id()].clear_draw_items(redraw_id);
        
        cx.nav_list_clear(self.draw_list.id());
        
        cx.draw_list_stack.push(self.draw_list.id());
    }
    
    pub fn begin(&mut self, cx: &mut Cx2d, walk: Walk) -> Redrawing {
        let will_redraw = cx.will_redraw(self, walk);
        self.begin_maybe(cx, will_redraw)
    }

    /// Detaches a retained list, discarding its paint and descendant overlays.
    pub fn release(&mut self, cx: &mut CxDraw) {
        let redraw_id = cx.cx.redraw_id;
        let list = &mut cx.cx.draw_lists[self.draw_list.id()];
        list.codeflow_parent_id = None;
        list.clear_draw_items(redraw_id);
        cx.nav_list_clear(self.draw_list.id());
        self.dirty_check_rect = Rect::default();
    }
}


impl<'a> CxDraw<'a> {
    
    pub fn new_draw_call(&mut self, draw_vars: &DrawVars) -> Option<&mut CxDrawItem> {
        return self.get_draw_call(false, draw_vars);
    }
    
    pub fn append_to_draw_call(&mut self, draw_vars: &DrawVars) -> Option<&mut CxDrawItem> {
        return self.get_draw_call(true, draw_vars);
    }
    
    pub fn get_current_draw_list_id(&self) -> Option<DrawListId> {
        self.draw_list_stack.last().cloned()
    }
    
    pub fn get_draw_call(&mut self, append: bool, draw_vars: &DrawVars) -> Option<&mut CxDrawItem> {
        let (list, slot) = self.draw_call_slot(append, draw_vars)?;
        Some(&mut self.draw_lists[list].draw_items[slot])
    }

    fn draw_call_slot(&mut self, append: bool, draw_vars: &DrawVars) -> Option<(DrawListId, usize)> {
        
        if draw_vars.draw_shader.is_none() {
            return None
        }
        let draw_shader = draw_vars.draw_shader.unwrap();
        
        if draw_shader.draw_shader_generation != self.draw_shaders.generation {
            return None
        }
        
        let sh = &self.cx.draw_shaders[draw_shader.draw_shader_id];
        
        let current_draw_list_id = *self.draw_list_stack.last().unwrap();
        let draw_list = &mut self.cx.draw_lists[current_draw_list_id];
        
        if append && !sh.mapping.flags.draw_call_always {
            if let Some(index) = draw_list.find_appendable_drawcall(sh, draw_vars) {
                return Some((current_draw_list_id, index));
            }
        }
        
        let slot = draw_list.append_draw_call(self.cx.redraw_id, sh, draw_vars).draw_item_id;
        Some((current_draw_list_id, slot))
    }
    
    fn instance_stream(&mut self, draw_vars: &DrawVars) -> Option<(InstanceArea, usize, &mut Option<InstanceBuffer>)> {
        let (draw_list_id, draw_item_id) = self.draw_call_slot(true, draw_vars)?;
        let items = &mut self.draw_lists[draw_list_id].draw_items;
        let redraw_id = items[draw_item_id].redraw_id;
        let (call, instances) = items.instance_stream_mut(draw_item_id);
        let area = InstanceArea {
            draw_list_id, draw_item_id, redraw_id, instance_count: 0,
            instance_offset: instances.as_ref().unwrap().len(),
        };
        Some((area, call.total_instance_slots, instances))
    }

    pub fn begin_many_instances(&mut self, draw_vars: &DrawVars) -> Option<ManyInstances> {
        let (instance_area, _, buffer) = self.instance_stream(draw_vars)?;
        Some(ManyInstances { instance_area, aligned: None, instances: buffer.take().unwrap() })
    }

    pub fn end_many_instances(&mut self, many_instances: ManyInstances) -> Area {
        let mut ia = many_instances.instance_area;
        let items = &mut self.draw_lists[ia.draw_list_id].draw_items;
        let (call, buffer) = items.instance_stream_mut(ia.draw_item_id);
        ia.instance_count = (many_instances.instances.len() - ia.instance_offset) / call.total_instance_slots;
        *buffer = Some(many_instances.instances);
        ia.into()
    }

    pub fn add_instance(&mut self, draw_vars: &DrawVars) -> Area {
        self.try_add_instance(draw_vars).expect("Data not multiple of total slots")
    }

    fn try_add_instance(&mut self, draw_vars: &DrawVars) -> Result<Area, ()> {
        let Some((mut area, stride, buffer)) = self.instance_stream(draw_vars) else {
            return Ok(Area::Empty);
        };
        let data = draw_vars.as_slice();
        if data.len() % stride != 0 { return Err(()); }
        area.instance_count = data.len() / stride;
        buffer.as_mut().unwrap().extend_from_slice(data);
        Ok(area.into())
    }
        
}

impl<'a,'b> Cx2d<'a,'b> {
    pub fn begin_many_aligned_instances(&mut self, draw_vars: &DrawVars) -> Option<ManyInstances> {
        let mut batch = self.begin_many_instances(draw_vars)?;
        batch.aligned = Some(self.align_list.len());
        self.align_list.push(AlignEntry::Unset);
        Some(batch)
    }

    pub fn end_many_instances(&mut self, many_instances: ManyInstances) -> Area {
        let aligned = many_instances.aligned;
        let area = self.cx.end_many_instances(many_instances);
        if let Some(aligned) = aligned {
            self.align_list[aligned] = AlignEntry::Area(area);
        }
        area
    }

    pub fn add_aligned_instance(&mut self, draw_vars: &DrawVars) -> Area {
        let Ok(area) = self.cx.try_add_instance(draw_vars) else {
            error!("Data not multiple of total slots");
            return Area::Empty;
        };
        if area != Area::Empty {
            self.align_list.push(AlignEntry::Area(area));
        }
        area
    }
    
    pub fn add_aligned_rect_area(&mut self, area: &mut Area, rect: Rect) {
        let draw_list_id = *self.draw_list_stack.last().unwrap();
        let draw_list = &mut self.cx.draw_lists[draw_list_id];
        // ok so we have to add
        let rect_id = draw_list.rect_areas.len();
        draw_list.rect_areas.push(CxRectArea {
            rect,
            draw_clip:Default::default(),
        });
        
        let new_area = Area::Rect(RectArea {
            draw_list_id,
            redraw_id: self.redraw_id,
            rect_id
        });
        self.align_list.push(AlignEntry::Area(new_area));
        self.update_area_refs(*area, new_area);
        *area = new_area;
    }
}

#[cfg(test)]
#[test]
fn retained_parent_transform_is_reapplied_to_rebuilt_children_without_repainting_idle_frames() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let pass = Pass::new(&mut cx);
    let parent = DrawList::new(&mut cx);
    let child = DrawList::new(&mut cx);
    for id in [parent.id(), child.id()] {
        cx.draw_lists[id].pass_id = Some(pass.pass_id());
    }
    cx.draw_lists[parent.id()].append_sub_list(7, child.id());
    let mut moved = Mat4::identity();
    moved.v[12] = 24.0;
    parent.set_view_transform(&mut cx, &moved);
    assert_eq!(child.get_view_transform(&cx).v, moved.v);
    cx.passes[pass.pass_id()].paint_dirty = false;
    parent.set_view_transform(&mut cx, &moved);
    assert!(!cx.passes[pass.pass_id()].paint_dirty);
    child.set_view_transform(&mut cx, &Mat4::identity());
    cx.passes[pass.pass_id()].paint_dirty = false;
    parent.set_view_transform(&mut cx, &moved);
    assert!(cx.passes[pass.pass_id()].paint_dirty);
    assert_eq!(child.get_view_transform(&cx).v, moved.v);
}

#[cfg(test)]
#[test]
fn retained_transform_tracks_rebuilt_edges_and_shared_render_children() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let parent = DrawList::new(&mut cx);
    let sibling = DrawList::new(&mut cx);
    let child = DrawList::new(&mut cx);
    let leaf = DrawList::new(&mut cx);
    let mut moved = Mat4::identity();
    moved.v[13] = 42.0;
    cx.draw_lists[parent.id()].append_sub_list(1, child.id());
    parent.set_view_transform(&mut cx, &moved);
    cx.draw_lists[child.id()].append_sub_list(2, leaf.id());
    parent.set_view_transform(&mut cx, &moved);
    assert_eq!(leaf.get_view_transform(&cx).v, moved.v);

    cx.draw_lists[sibling.id()].append_sub_list(3, leaf.id());
    sibling.set_view_transform(&mut cx, &Mat4::identity());
    assert_eq!(leaf.get_view_transform(&cx).v, Mat4::identity().v);
    parent.set_view_transform(&mut cx, &moved);
    assert_eq!(leaf.get_view_transform(&cx).v, moved.v);
    cx.draw_lists[child.id()].detach_sub_list(leaf.id());
    parent.set_view_transform(&mut cx, &Mat4::identity());
    assert_eq!(leaf.get_view_transform(&cx).v, moved.v);
    assert_eq!(child.get_view_transform(&cx).v, Mat4::identity().v);

    cx.draw_lists[parent.id()].append_sub_list(4, leaf.id());
    parent.set_view_transform(&mut cx, &moved);
    drop(leaf);
    let replacement = DrawList::new(&mut cx);
    parent.set_view_transform(&mut cx, &Mat4::identity());
    parent.set_view_transform(&mut cx, &moved);
    assert_eq!(replacement.get_view_transform(&cx).v, Mat4::identity().v);
}

#[derive(Debug)]
pub struct ManyInstances {
    pub instance_area: InstanceArea,
    pub aligned: Option<usize>,
    pub instances: InstanceBuffer
}

#[derive(Clone)]
pub struct AlignedInstance {
    pub inst: InstanceArea,
    pub index: usize
}

pub type Redrawing = Result<(), ()>;

pub trait RedrawingApi {
    fn no() -> Redrawing {Result::Err(())}
    fn yes() -> Redrawing {Result::Ok(())}
    fn is_redrawing(&self) -> bool;
    fn is_not_redrawing(&self) -> bool;
    fn expect_redraw(&self);
}

impl RedrawingApi for Redrawing {
    fn is_redrawing(&self) -> bool {
        match *self {
            Result::Ok(_) => true,
            Result::Err(_) => false
        }
    }
    fn is_not_redrawing(&self) -> bool {
        match *self {
            Result::Ok(_) => false,
            Result::Err(_) => true
        }
    }
    fn expect_redraw(&self) {
        if !self.is_redrawing() {
            panic!("assume_redraw_yes it should redraw")
        }
    }
}
