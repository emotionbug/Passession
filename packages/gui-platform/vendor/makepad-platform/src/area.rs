use {
    crate::{
        makepad_math::*,
        makepad_shader_compiler::{
            ShaderTy
        },
        makepad_live_compiler::{
            LiveId,
        },
        draw_list::{CxDrawCall, CxDrawList, CxRectArea, DrawListId, InstanceBuffer},
        pass::CxPassParent,
        cx::Cx
    }
};

#[derive(Clone, Hash, Ord, PartialOrd, Eq, Debug, PartialEq, Copy)]
pub struct InstanceArea {
    pub draw_list_id: DrawListId,
    pub draw_item_id: usize,
    pub instance_offset: usize,
    pub instance_count: usize,
    pub redraw_id: u64
}
/*
#[derive(Clone, Hash, Ord, PartialOrd, Eq, Debug, PartialEq, Copy)]
pub struct DrawListArea {
    pub draw_list_id: DrawListId,
    pub redraw_id: u64
}*/

#[derive(Clone, Hash, Ord, PartialOrd, Eq, Debug, PartialEq, Copy)]
pub struct RectArea {
    pub draw_list_id: DrawListId,
    pub rect_id: usize,
    pub redraw_id: u64
}

#[derive(Clone, Debug, Hash, PartialEq, Ord, PartialOrd, Eq, Copy)]
pub enum Area {
    Empty,
    Instance(InstanceArea),
    //DrawList(DrawListArea),
    Rect(RectArea)
}

impl Default for Area {
    fn default() -> Area {
        Area::Empty
    }
}

pub struct DrawReadRef<'a> {
    pub repeat: usize,
    pub stride: usize,
    pub buffer: &'a [f32]
}

pub struct DrawWriteRef<'a> {
    pub repeat: usize,
    pub stride: usize,
    pub buffer: &'a mut [f32]
}

impl Into<Area> for InstanceArea {
    fn into(self) -> Area {
        Area::Instance(self)
    }
}

impl InstanceArea {
    // The backing slot can outlive both its paint and its draw-list owner.
    fn resolve<'a>(&self, cx: &'a Cx) -> Option<(&'a CxDrawList, &'a CxDrawCall, &'a [f32])> {
        let list = cx.draw_lists.checked_index(self.draw_list_id)?;
        if self.instance_count == 0 || list.redraw_id != self.redraw_id || self.draw_item_id >= list.draw_items.len() {
            return None;
        }
        let item = &list.draw_items[self.draw_item_id];
        let call = item.draw_call()?;
        let buf = item.instances.as_deref()?;
        if call.draw_shader.draw_shader_generation != cx.draw_shaders.generation
            || self.instance_count.checked_mul(call.total_instance_slots)? > buf.len().checked_sub(self.instance_offset)?
        {
            return None;
        }
        Some((list, call, buf))
    }
}

impl RectArea {
    fn owner<'a>(&self, cx: &'a Cx) -> Option<&'a CxDrawList> {
        cx.draw_lists.checked_index(self.draw_list_id).filter(|list| list.redraw_id == self.redraw_id)
    }

    fn resolve<'a>(&self, cx: &'a Cx) -> Option<(&'a CxDrawList, &'a CxRectArea)> {
        let list = self.owner(cx)?;
        Some((list, list.rect_areas.get(self.rect_id)?))
    }
}

pub(crate) fn update_slots(dst: &mut [f32], src: &[f32]) -> bool {
    let dst = &mut dst[..src.len()];
    if dst.iter().zip(src).all(|(a, b)| a.to_bits() == b.to_bits()) { return false; }
    dst.copy_from_slice(src);
    true
}

pub(crate) fn update_rect_fields(
    buf: &mut InstanceBuffer, offset: usize, count: usize,
    mapping: &crate::draw_shader::CxDrawShaderMapping, rect: &Rect,
) -> bool {
    let mut changed = false;
    for (slot, xy) in [(mapping.rect_pos, rect.pos), (mapping.rect_size, rect.size)] {
        if let Some(slot) = slot {
            changed |= buf.update_field(offset + slot, mapping.instances.total_slots, count, &[xy.x as f32, xy.y as f32]);
        }
    }
    changed
}

impl Area {
    pub fn area(&self)->Self{
        self.clone()
    }
    
    #[track_caller]
    pub fn redraw(&self, cx: &mut Cx) {
        cx.redraw_area(*self);
    }
    
    
    pub fn valid_instance(&self, cx: &Cx) -> Option<&InstanceArea> {
        if self.is_valid(cx) {
            if let Self::Instance(inst) = self {
                return Some(inst)
            }
        }
        None
    }
    
    pub fn is_empty(&self) -> bool {
        if let Area::Empty = self {
            return true
        }
        false
    }
    
    pub fn draw_list_id(&self) -> Option<DrawListId> {
        return match self {
            Area::Instance(inst) => {
                Some(inst.draw_list_id)
            },
            Area::Rect(list) => {
                Some(list.draw_list_id)
            }
            _ => None
        }
    }
    
    pub fn redraw_id(&self) -> Option<u64> {
        return match self {
            Area::Instance(inst) => {
                Some(inst.redraw_id)
            },
            Area::Rect(list) => {
                Some(list.redraw_id)
            }
            _ => None
        }
    }
    
    pub fn is_first_instance(&self) -> bool {
        return match self {
            Area::Instance(inst) => {
                inst.instance_offset == 0
            },
            _ => false,
        }
    }
    
    pub fn is_valid(&self, cx: &Cx) -> bool {
        match self {
            Area::Instance(inst) => inst.resolve(cx).is_some(),
            Area::Rect(ra) => ra.owner(cx).is_some(),
            Area::Empty => false,
        }
    }

    /// Whether retained paint for this area is still connected to a live pass.
    /// A child's own redraw id can remain valid after an ancestor hides it.
    pub fn is_attached(&self, cx: &Cx) -> bool {
        if !self.is_valid(cx) {
            return false;
        }
        let Some(mut id) = self.draw_list_id() else {
            return false;
        };
        while let Some(list) = cx.draw_lists.checked_index(id) {
            let Some(parent_id) = list.codeflow_parent_id else {
                return list.pass_id.is_some_and(|pass| {
                    let pass = &cx.passes[pass];
                    pass.main_draw_list_id == Some(id)
                        && match pass.parent {
                            CxPassParent::Window(window) => cx.windows.is_created(window),
                            _ => true,
                        }
                });
            };
            let Some(parent) = cx.draw_lists.checked_index(parent_id) else {
                return false;
            };
            if list.codeflow_parent_redraw_id != parent.redraw_id {
                return false;
            }
            id = parent_id;
        }
        false
    }

    // returns the final screen rect
    pub fn clipped_rect(&self, cx: &Cx) -> Rect {
        return match self {
            Area::Instance(inst) => {
                let Some((draw_list, draw_call, buf)) = inst.resolve(cx) else {
                    return Rect::default();
                };
                let sh = &cx.draw_shaders[draw_call.draw_shader.draw_shader_id];
                if let Some(rect_pos) = sh.mapping.rect_pos {
                    let pos = dvec2(
                        buf[inst.instance_offset + rect_pos + 0] as f64, 
                        buf[inst.instance_offset + rect_pos + 1] as f64
                    );
                    if let Some(rect_size) = sh.mapping.rect_size {
                        let size = dvec2(buf[inst.instance_offset + rect_size + 0] as f64, buf[inst.instance_offset + rect_size + 1] as f64);
                        if let Some(draw_clip) = sh.mapping.draw_clip {
                            let p1= dvec2(
                                buf[inst.instance_offset + draw_clip + 0] as f64,
                                buf[inst.instance_offset + draw_clip + 1] as f64,
                            );
                            let p2 = dvec2(
                                buf[inst.instance_offset + draw_clip + 2] as f64,
                                buf[inst.instance_offset + draw_clip + 3] as f64
                            );
                            if draw_list.draw_list_has_clip{
                                let p3 = dvec2(
                                    draw_list.draw_list_uniforms.view_clip.x as f64,
                                    draw_list.draw_list_uniforms.view_clip.y as f64,
                                );
                                let p4 = dvec2(
                                    draw_list.draw_list_uniforms.view_clip.z as f64,
                                    draw_list.draw_list_uniforms.view_clip.w as f64,
                                );
                                let shift = dvec2(
                                    draw_list.draw_list_uniforms.view_shift.x as f64,
                                    draw_list.draw_list_uniforms.view_shift.y as f64
                                );
                                return Rect{pos,size}.clip((p1,p2)).translate(shift).clip((p3,p4));
                            }
                            else{
                                return Rect{pos,size}.clip((p1,p2));
                            }
                        }
                    }
                }
                Rect::default()
            },
            Area::Rect(ra) => {
                let Some((draw_list, rect_area)) = ra.resolve(cx) else {
                    return Rect::default();
                };
                if draw_list.draw_list_has_clip{
                    let p3 = dvec2(
                        draw_list.draw_list_uniforms.view_clip.x as f64,
                        draw_list.draw_list_uniforms.view_clip.y as f64,
                    );
                    let p4 = dvec2(
                        draw_list.draw_list_uniforms.view_clip.z as f64,
                        draw_list.draw_list_uniforms.view_clip.w as f64,
                    );
                    let shift = dvec2(
                        draw_list.draw_list_uniforms.view_shift.x as f64,
                        draw_list.draw_list_uniforms.view_shift.y as f64
                    );
                    return rect_area.rect.clip(rect_area.draw_clip).translate(shift).clip((p3,p4));
                }
                else{
                    return rect_area.rect.clip(rect_area.draw_clip);
                }                
            },
            _ => Rect::default(),
        }
    }
    
    pub fn rect(&self, cx: &Cx) -> Rect {
        return match self {
            Area::Instance(inst) => {
                let Some((_, draw_call, buf)) = inst.resolve(cx) else {
                    return Rect::default();
                };
                let sh = &cx.draw_shaders[draw_call.draw_shader.draw_shader_id];
                if let Some(rect_pos) = sh.mapping.rect_pos {
                    let pos = dvec2(buf[inst.instance_offset + rect_pos + 0] as f64, buf[inst.instance_offset + rect_pos + 1] as f64);
                    if let Some(rect_size) = sh.mapping.rect_size {
                        let size = dvec2(buf[inst.instance_offset + rect_size + 0] as f64, buf[inst.instance_offset + rect_size + 1] as f64);
                        return Rect{pos,size};
                    }
                }
                Rect::default()
            },
            Area::Rect(ra) => ra.resolve(cx).map_or_else(Rect::default, |(_, area)| area.rect),
            _ => Rect::default(),
        }
    }
    
    pub fn abs_to_rel(&self, cx: &Cx, abs: DVec2) -> DVec2 {
        return match self {
            Area::Instance(inst) => {
                let Some((_, draw_call, buf)) = inst.resolve(cx) else { return abs; };
                let sh = &cx.draw_shaders[draw_call.draw_shader.draw_shader_id];
                if let Some(rect_pos) = sh.mapping.rect_pos {
                    let x = buf[inst.instance_offset + rect_pos + 0] as f64; 
                    let y = buf[inst.instance_offset + rect_pos + 1] as f64;
                    return DVec2 {
                        x: abs.x - x,
                        y: abs.y - y
                    }
                }
                abs
            },
            Area::Rect(ra) => ra.resolve(cx).map_or(abs, |(_, area)| abs - area.rect.pos),
            _ => abs,
        }
    }
    
    pub fn set_rect(&self, cx: &mut Cx, rect: &Rect) {
        match self {
            Area::Instance(inst) => {
                let Some((_, call, _)) = inst.resolve(cx) else { return };
                let mapping = &cx.draw_shaders[call.draw_shader.draw_shader_id].mapping;
                let cxview = &mut cx.draw_lists[inst.draw_list_id];
                let item = cxview.draw_items.edit_item_mut(inst.draw_item_id);
                let buf = item.instances.as_mut().unwrap();
                if !update_rect_fields(buf, inst.instance_offset, 1, mapping, rect) { return; }
                item.kind.draw_call_mut().unwrap().mark_instances_changed();
                if let Some(pass_id) = cxview.pass_id {
                    cx.passes[pass_id].paint_dirty = true;
                }
            },
            Area::Rect(ra) => {
                if ra.resolve(cx).is_none() { return; }
                cx.draw_lists[ra.draw_list_id].rect_areas[ra.rect_id].rect = *rect;
            },
            _ => ()
        }
    }
    
    /// For animation samples, an unchanged value is a successful write but does
    /// not require a GPU upload, material reindex or another presentation.
    pub fn set_shader_field(&self, cx: &mut Cx, id: LiveId, ty: ShaderTy, value: &[f32]) -> bool {
        let Area::Instance(inst) = self else { return false };
        let Some((_, call, _)) = inst.resolve(cx) else { return false };
        let mapping = &cx.draw_shaders[call.draw_shader.draw_shader_id].mapping;
        let list = &mut cx.draw_lists[inst.draw_list_id];
        let item = list.draw_items.edit_item_mut(inst.draw_item_id);
        if let Some(input) = mapping.user_uniforms.inputs.iter().find(|input| input.id == id) {
            assert!(input.ty == ty && input.slots == value.len());
            let call = item.kind.draw_call_mut().unwrap();
            if !update_slots(&mut call.user_uniforms[input.offset..], value) { return true; }
            list.draw_items[inst.draw_item_id].kind.draw_call_mut().unwrap().mark_uniforms_changed();
        } else {
            let input = mapping.instances.inputs.iter().find(|input| input.id == id)
                .expect("instance field not found");
            assert!(input.ty == ty && input.slots == value.len());
            if !item.instances.as_mut().unwrap().update_field(
                inst.instance_offset + input.offset, mapping.instances.total_slots, inst.instance_count, value,
            ) { return true; }
            item.kind.draw_call_mut().unwrap().mark_instances_changed();
        }
        if let Some(pass) = list.pass_id { cx.passes[pass].paint_dirty = true; }
        true
    }

    pub fn get_read_ref<'a>(&self, cx: &'a Cx, id: LiveId, ty: ShaderTy) -> Option<DrawReadRef<'a >> {
        match self {
            Area::Instance(inst) => {
                let (_, draw_call, buf) = inst.resolve(cx)?;
                let sh = &cx.draw_shaders[draw_call.draw_shader.draw_shader_id];
                if let Some(input) = sh.mapping.user_uniforms.inputs.iter().find( | input | input.id == id) {
                    if input.ty != ty {
                        panic!("get_read_ref wrong uniform type, expected {:?} got: {:?}!", input.ty, ty);
                    }
                    return Some(
                        DrawReadRef {
                            repeat: 1,
                            stride: 0,
                            buffer: &draw_call.user_uniforms[input.offset..]
                        }
                    )
                }
                if let Some(input) = sh.mapping.instances.inputs.iter().find( | input | input.id == id) {
                    if input.ty != ty {
                        panic!("get_read_ref wrong instance type, expected {:?} got: {:?}!", input.ty, ty);
                    }
                    return Some(
                        DrawReadRef {
                            repeat: inst.instance_count,
                            stride: sh.mapping.instances.total_slots,
                            buffer: &buf[(inst.instance_offset + input.offset)..],
                        }
                    )
                }
                panic!("get_read_ref property not found! {}", id);
            }
            _ => (),
        }
        None
    }
    
    pub fn get_write_ref<'a>(&self, cx: &'a mut Cx, id: LiveId, ty: ShaderTy, name: &str) -> Option<DrawWriteRef<'a >> {
        match self {
            Area::Instance(inst) => {
                let shader = inst.resolve(cx)?.1.draw_shader.draw_shader_id;
                let sh = &cx.draw_shaders[shader];
                let draw_list = &mut cx.draw_lists[inst.draw_list_id];
                
                if let Some(input) = sh.mapping.user_uniforms.inputs.iter().find( | input | input.id == id) {
                    if input.ty != ty {
                        panic!("get_write_ref {} wrong uniform type, expected {:?} got: {:?}!", name, input.ty, ty);
                    }
                    
                    cx.passes[draw_list.pass_id.unwrap()].paint_dirty = true;
                    let draw_call = draw_list.draw_items[inst.draw_item_id].kind.draw_call_mut().unwrap();
                    draw_call.mark_uniforms_changed();
                    
                    return Some(
                        DrawWriteRef {
                            repeat: 1,
                            stride: 0,
                            buffer: &mut draw_call.user_uniforms[input.offset..]
                        }
                    )
                }
                if let Some(input) = sh.mapping.instances.inputs.iter().find( | input | input.id == id) {
                    if input.ty != ty {
                        panic!("get_write_ref {} wrong instance type, expected {:?} got: {:?}!", name, input.ty, ty);
                    }
                    
                    cx.passes[draw_list.pass_id.unwrap()].paint_dirty = true;
                    let (_, buffer) = draw_list.draw_items.instance_stream_mut(inst.draw_item_id);
                    let stride = sh.mapping.instances.total_slots;
                    let start = inst.instance_offset + input.offset;
                    let end = start + (inst.instance_count - 1) * stride + input.slots;
                    return Some(
                        DrawWriteRef {
                            repeat: inst.instance_count,
                            stride,
                            buffer: buffer.as_mut().unwrap().range_mut(start..end)
                        }
                    )
                }
                panic!("get_write_ref {} property not found!", name);
            }
            _ => (),
        }
        None
    }
}

