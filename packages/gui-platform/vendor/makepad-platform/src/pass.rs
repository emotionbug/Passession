use crate::{
    makepad_live_compiler::{
        LiveType,
        LiveNode,
        LiveModuleId,
        LiveTypeInfo,
        LiveNodeSliceApi
    },
    makepad_live_tokenizer::{LiveErrorOrigin, live_error_origin},
    makepad_live_id::*,
    makepad_math::*,
    id_pool::*,
    area::Area,
    window::WindowId,
    os::CxOsPass,
    cx::Cx,
    draw_list::DrawListId,
    live_traits::*,
    texture::{
        Texture,
    }
};

use std::{cell::RefCell, rc::Rc};

#[derive(Debug)]
pub struct Pass(PoolId, Rc<RefCell<LivePasses>>);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PassId(pub(crate) usize, u64);

// Handles can disappear between Draw and the next render-thread cleanup.
// Keep the live set dense immediately, independently of resource retirement.
#[derive(Default, Debug)]
struct LivePasses {
    all: PassSet,
    dirty: PassSet,
}

#[derive(Default, Debug)]
struct PassSet {
    ids: Vec<PassId>,
    positions: Vec<usize>,
}

impl PassSet {
    fn contains(&self, id: PassId) -> bool {
        self.positions.get(id.0).and_then(|&i| self.ids.get(i)) == Some(&id)
    }

    fn insert(&mut self, id: PassId) -> bool {
        if self.contains(id) { return false; }
        self.positions[id.0] = self.ids.len();
        self.ids.push(id);
        true
    }

    fn remove(&mut self, id: PassId) {
        if !self.contains(id) { return; }
        let index = self.positions[id.0];
        self.ids.swap_remove(index);
        if let Some(&moved) = self.ids.get(index) {
            self.positions[moved.0] = index;
        }
    }
}

impl LivePasses {
    fn insert(&mut self, id: PassId) {
        // Grow slot indices at allocation, never on a high-index first paint.
        if id.0 == self.all.positions.len() {
            self.all.positions.push(usize::MAX);
            self.dirty.positions.push(usize::MAX);
        }
        self.all.insert(id);
    }

    fn enqueue(&mut self, id: PassId, pass: &mut CxPass, tracked: bool) {
        // An explicit repaint (expose, retry, child texture, ...) wins even
        // if the draw list already requested a damage-tracked frame.
        if self.dirty.insert(id) || !tracked {
            pass.tracked_redraw = tracked;
        }
    }

    fn enqueue_bound(&mut self, id: PassId, pass: &mut CxPass) {
        if pass.main_draw_list_id.is_some() {
            self.enqueue(id, pass, false);
        }
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        let mut live = self.1.borrow_mut();
        live.dirty.remove(self.pass_id());
        live.all.remove(self.pass_id());
    }
}

#[derive(Default)]
pub struct CxPassPool(
    pub(crate) IdPool<CxPass>,
    #[cfg(any(target_os = "linux", target_os = "android"))] pub(crate) Vec<CxOsPass>,
    PassGraph,
);
impl CxPassPool {
    fn alloc(&mut self) -> Pass {
        self.release_unused();
        let Self(pool, .., graph) = self;
        let pass = Pass(pool.alloc(), graph.live.clone());
        let id = pass.pass_id();
        graph.live.borrow_mut().insert(id);
        if id.0 == graph.links.nodes.len() {
            graph.links.nodes.push(PassNode::default());
        }
        // A replacement may restore the same live count with different edges.
        graph.order.clear();
        graph.windows.clear();
        pass
    }

    pub(crate) fn release_unused(&mut self) {
        self.0.for_each_newly_freed(|pass| {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if pass.os.has_resources() {
                self.1.push(std::mem::take(&mut pass.os));
            }
            *pass = CxPass::default();
        });
    }
    
    pub fn id_iter(&self) -> PassIterator {
        let Self(_, .., graph) = self;
        PassIterator { live: graph.live.clone(), cur: 0 }
    }

    pub(crate) fn live_count(&self) -> usize {
        let Self(_, .., graph) = self;
        graph.live.borrow().all.ids.len()
    }

    // Window and retained draw-list links can outlive their pass handle.
    pub fn checked_index(&self, id: PassId) -> Option<&CxPass> {
        let Self(pool, .., graph) = self;
        graph.live.borrow().all.contains(id).then(|| &pool.pool[id.0].item)
    }

    #[cfg(all(target_os = "linux", not(any(linux_direct, target_env = "ohos"))))]
    pub(crate) fn checked_index_mut(&mut self, id: PassId) -> Option<&mut CxPass> {
        self.checked_index(id)?;
        Some(&mut self[id])
    }

    pub fn mark_dirty(&mut self, id: Option<PassId>) {
        if let Some(id) = id {
            self.queue(id, false);
        }
    }

    /// Only a main draw-list rebuild can be satisfied by unchanged damage.
    pub fn mark_drawn(&mut self, id: PassId) {
        self.queue(id, true);
    }

    fn queue(&mut self, id: PassId, tracked: bool) {
        let Self(pool, .., graph) = self;
        let mut live = graph.live.borrow_mut();
        if live.all.contains(id) {
            live.enqueue(id, &mut pool.pool[id.0], tracked);
        }
    }

    pub fn clear_dirty(&mut self, id: PassId) {
        let Self(_, .., graph) = self;
        // Render setup can consume the request before damage collection.
        graph.live.borrow_mut().dirty.remove(id);
    }

    pub fn is_dirty(&self, id: PassId) -> bool {
        let Self(_, .., graph) = self;
        graph.live.borrow().dirty.contains(id)
    }

    pub(crate) fn dirty_ids(&self) -> std::cell::Ref<'_, [PassId]> {
        let Self(_, .., graph) = self;
        std::cell::Ref::map(graph.live.borrow(), |live| live.dirty.ids.as_slice())
    }

    pub(crate) fn any_dirty(&self) -> bool {
        !self.dirty_ids().is_empty()
    }

    #[cfg(all(target_os = "linux", not(any(linux_direct, target_env = "ohos"))))]
    pub(crate) fn repaint_bound(&mut self, id: Option<PassId>) {
        let Self(pool, .., graph) = self;
        let mut live = graph.live.borrow_mut();
        if let Some(id) = id.filter(|&id| live.all.contains(id)) {
            live.enqueue_bound(id, &mut pool.pool[id.0]);
        }
    }

    // Context loss invalidates names even in slots awaiting retirement.
    #[cfg(any(target_arch = "wasm32", target_os = "linux", target_os = "android"))]
    pub(crate) fn invalidate_resources(&mut self, mut invalidate: impl FnMut(&mut CxPass)) {
        let Self(pool, .., graph) = self;
        let mut live = graph.live.borrow_mut();
        for (slot, pass) in pool.pool.iter_mut().enumerate() {
            invalidate(pass);
            let id = PassId(slot, pass.generation);
            if live.all.contains(id) {
                live.enqueue_bound(id, pass);
            }
        }
    }

    pub(crate) fn invalidate_windows(&mut self, repaint: bool) {
        let Self(pool, .., graph) = self;
        graph.refresh(&mut pool.pool);
        let mut live = graph.live.borrow_mut();
        for &id in &graph.windows {
            let pass = &mut pool.pool[id.0].item;
            pass.damage_epoch = pass.damage_epoch.wrapping_add(1);
            if repaint { live.enqueue(id, pass, false); }
        }
    }

    pub(crate) fn repaint_subtree(&mut self, root: PassId, mut trace: impl FnMut()) {
        let Self(pool, .., graph) = self;
        if !graph.live.borrow().all.contains(root) { return; }
        graph.refresh(&mut pool.pool);
        let mut live = graph.live.borrow_mut();
        graph.links.visit += 1;
        graph.links.walk(root, PassWalk::Children, |id| {
            trace();
            live.enqueue(id, &mut pool.pool[id.0], false);
        });
    }

    pub(crate) fn visit(
        &mut self,
        root: PassId,
        direction: PassWalk,
        mut visit: impl FnMut(Option<DrawListId>),
    ) {
        let Self(pool, .., graph) = self;
        if !graph.live.borrow().all.contains(root) { return; }
        graph.refresh(&mut pool.pool);
        graph.links.visit += 1;
        graph.links.walk(root, direction, |id| visit(pool.pool[id.0].main_draw_list_id));
    }

    pub(crate) fn repaint_order(&mut self, demo: bool) -> Rc<Vec<PassId>> {
        let Self(pool, .., graph) = self;
        let passes = &mut pool.pool;
        if demo || !graph.live.borrow().dirty.ids.is_empty() {
            graph.refresh(passes);
        }
        let mut live = graph.live.borrow_mut();
        if demo {
            for &id in &graph.order {
                live.enqueue_bound(id, &mut passes[id.0]);
            }
        }

        // The queue grows as we propagate. Each pass owns one entry, so
        // shared ancestors and cycles process each edge at most once.
        let mut cursor = 0;
        while cursor < live.dirty.ids.len() {
            let id = live.dirty.ids[cursor];
            cursor += 1;
            if let CxPassParent::Pass(parent) = passes[id.0].parent {
                live.enqueue_bound(parent, &mut passes[parent.0]);
            }
        }

        // Backends clear and requeue passes while rendering. Keep a stable
        // snapshot, reusing its allocation unless a caller still holds it.
        if Rc::strong_count(&graph.frame) != 1 { graph.frame = Rc::default(); }
        let out = Rc::make_mut(&mut graph.frame);
        out.clear();
        let dirty = &live.dirty;
        if dirty.ids.len() == graph.order.len() {
            out.extend_from_slice(&graph.order);
        } else if dirty.ids.len() > graph.order.len() / 2 {
            // A dense frame is cheaper to filter in rank order than sort.
            out.reserve(dirty.ids.len());
            out.extend(graph.order.iter().copied().filter(|&id| dirty.contains(id)));
        } else {
            out.extend_from_slice(&dirty.ids);
            out.sort_unstable_by_key(|id| graph.links.nodes[id.0].rank);
        }
        graph.frame.clone()
    }
}

pub struct PassIterator {
    live: Rc<RefCell<LivePasses>>,
    cur: usize,
}

impl Iterator for PassIterator {
    type Item = PassId;
    fn next(&mut self) -> Option<Self::Item> {
        let id = *self.live.borrow().all.ids.get(self.cur)?;
        self.cur += 1;
        Some(id)
    }
}

#[derive(Default)]
struct PassGraph {
    live: Rc<RefCell<LivePasses>>,
    changed: Vec<usize>,
    links: PassLinks,
    order: Vec<PassId>,
    windows: Vec<PassId>,
    frame: Rc<Vec<PassId>>,
}

#[derive(Default)]
struct PassNode {
    parent: CxPassParent,
    first_child: Option<PassId>,
    next_sibling: Option<PassId>,
    rank: usize,
    changed: bool,
    visit: u64,
}

#[derive(Default)]
struct PassLinks {
    nodes: Vec<PassNode>,
    stack: Vec<(PassId, bool)>,
    visit: u64,
}

#[derive(Clone, Copy)]
pub(crate) enum PassWalk {
    Parents,
    Children,
    Paint,
}

impl PassGraph {
    fn refresh(&mut self, pool: &mut [IdPoolItem<CxPass>]) {
        let live = &self.live.borrow().all;
        let nodes = &mut self.links.nodes;
        let mut rebuild = self.order.len() != live.ids.len();
        // IndexMut also covers direct parent writes from CxDraw and overlays.
        // Changing only uniforms, damage or dirty bits keeps the traversal.
        for slot in self.changed.drain(..) {
            nodes[slot].changed = false;
            rebuild |= nodes[slot].parent != pool[slot].parent;
        }
        if !rebuild { return; }

        for &id in &live.ids {
            let pass = &mut pool[id.0];
            if matches!(pass.parent, CxPassParent::Pass(parent) if !live.contains(parent)) {
                pass.parent = CxPassParent::None;
            }
            nodes[id.0] = PassNode { parent: pass.parent.clone(), ..Default::default() };
        }
        // Prepend children; the LIFO walk then visits siblings in live order.
        for &id in &live.ids {
            if let CxPassParent::Pass(parent) = nodes[id.0].parent {
                nodes[id.0].next_sibling = nodes[parent.0].first_child.replace(id);
            }
        }

        self.order.clear();
        self.windows.clear();
        self.links.visit += 1;
        // Standalone textures (atlases) precede window/XR trees. A component
        // with no root is cyclic; still schedule each member exactly once.
        for &id in live.ids.iter().rev() {
            if matches!(pool[id.0].parent, CxPassParent::None) {
                self.links.walk(id, PassWalk::Paint, |id| self.order.push(id));
            }
        }
        for &id in &live.ids {
            match pool[id.0].parent {
                CxPassParent::Window(_) => self.windows.push(id),
                CxPassParent::Xr => {}
                _ => continue,
            }
            self.links.walk(id, PassWalk::Paint, |id| self.order.push(id));
        }
        if self.order.len() != live.ids.len() {
            for &id in &live.ids {
                self.links.walk(id, PassWalk::Paint, |id| self.order.push(id));
            }
        }
        for (rank, id) in self.order.iter().enumerate() {
            self.links.nodes[id.0].rank = rank;
        }
    }
}

impl PassLinks {
    fn walk(&mut self, root: PassId, direction: PassWalk, mut emit: impl FnMut(PassId)) {
        self.stack.push((root, false));
        while let Some((id, finish)) = self.stack.pop() {
            if finish {
                emit(id);
                continue;
            }
            let node = &mut self.nodes[id.0];
            if node.visit == self.visit { continue; }
            node.visit = self.visit;
            match direction {
                PassWalk::Paint => self.stack.push((id, true)),
                PassWalk::Children => emit(id),
                PassWalk::Parents => {
                    emit(id);
                    if let CxPassParent::Pass(parent) = node.parent {
                        self.stack.push((parent, false));
                    }
                    continue;
                }
            }
            let mut child = node.first_child;
            while let Some(id) = child {
                self.stack.push((id, false));
                child = self.nodes[id.0].next_sibling;
            }
        }
    }
}

impl std::ops::Index<PassId> for CxPassPool {
    type Output = CxPass;
    fn index(&self, index: PassId) -> &Self::Output {
        let slot = &self.0.pool[index.0];
        assert_eq!(slot.generation, index.1, "recycled pass id");
        &slot.item
    }
}

impl std::ops::IndexMut<PassId> for CxPassPool {
    fn index_mut(&mut self, index: PassId) -> &mut Self::Output {
        let Self(pool, .., graph) = self;
        let slot = &mut pool.pool[index.0];
        assert_eq!(slot.generation, index.1, "recycled pass id");
        if !graph.order.is_empty() && !graph.links.nodes[index.0].changed {
            graph.links.nodes[index.0].changed = true;
            graph.changed.push(index.0);
        }
        &mut slot.item
    }
}

impl LiveHook for Pass {}
impl LiveNew for Pass {
    fn live_design_with(_cx:&mut Cx){}
    fn new(cx: &mut Cx) -> Self {
        let pass = cx.passes.alloc();
        pass
    }
    
    fn live_type_info(_cx: &mut Cx) -> LiveTypeInfo {
        LiveTypeInfo {
            module_id: LiveModuleId::from_str(&module_path!()).unwrap(),
            live_type: LiveType::of::<Self>(),
            fields: Vec::new(),
            live_ignore: true,
            //kind: LiveTypeKind::Object,
            type_name: id_lut!(Pass)
        }
    }
}

impl LiveApply for Pass {
    
    fn apply(&mut self, cx: &mut Cx, apply: &mut Apply, start_index: usize, nodes: &[LiveNode]) -> usize {
        
        if !nodes[start_index].value.is_structy_type() {
            cx.apply_error_wrong_type_for_struct(live_error_origin!(), start_index, nodes, live_id!(View));
            return nodes.skip_node(start_index);
        }
        
        let mut index = start_index + 1;
        loop {
            if nodes[index].value.is_close() {
                index += 1;
                break;
            }
            match nodes[index].id {
                live_id!(clear_color) => cx.passes[self.pass_id()].clear_color = LiveNew::new_apply_mut_index(cx, apply, &mut index, nodes),
                live_id!(dont_clear) => cx.passes[self.pass_id()].dont_clear = LiveNew::new_apply_mut_index(cx, apply, &mut index, nodes),
                _ => {
                    cx.apply_error_no_matching_field(live_error_origin!(), index, nodes);
                    index = nodes.skip_node(index);
                }
            }
        }
        return index;
    }
}

impl Pass {
    pub fn id_equals(&self, id:usize)->bool{
        self.0.id == id
    }
    
    pub fn new_with_name(cx: &mut Cx, name:&str) -> Self {
        let pass = cx.passes.alloc();
        pass.set_pass_name(cx, name);
        pass
    }
    
    pub fn pass_id(&self) -> PassId {PassId(self.0.id, self.0.generation)}
    
        
    pub fn set_as_xr_pass(&self, cx: &mut Cx) {
        let cxpass = &mut cx.passes[self.pass_id()];
        cxpass.parent = CxPassParent::Xr;
    }
    
    pub fn set_pass_parent(&self, cx: &mut Cx, pass: &Pass) {
        let cxpass = &mut cx.passes[self.pass_id()];
        cxpass.parent = CxPassParent::Pass(pass.pass_id());
    }
    
    pub fn set_pass_name(&self, cx: &mut Cx, name: &str) {
        let cxpass = &mut cx.passes[self.pass_id()];
        cxpass.debug_name = name.to_string();
    }
    
    pub fn pass_name<'a>(&self, cx: &'a mut Cx)->&'a str{
        let cxpass = &mut cx.passes[self.pass_id()];
        &cxpass.debug_name
    }
    
    pub fn set_size(&self, cx: &mut Cx, pass_size: DVec2) {
        let mut pass_size = pass_size;
        if pass_size.x < 1.0 {pass_size.x = 1.0};
        if pass_size.y < 1.0 {pass_size.y = 1.0};
        let cxpass = &mut cx.passes[self.pass_id()];
        cxpass.pass_rect = Some(CxPassRect::Size(pass_size));
    }

    pub fn size(&self, cx: &mut Cx)->Option<DVec2> {
        let cxpass = &mut cx.passes[self.pass_id()];
        if let Some(CxPassRect::Size(size)) = &cxpass.pass_rect{
            return Some(*size)
        } 
        None
    }
        
    pub fn set_window_clear_color(&self, cx: &mut Cx, clear_color: Vec4) {
        let cxpass = &mut cx.passes[self.pass_id()];
        cxpass.clear_color = clear_color;
    }
    
    pub fn clear_color_textures(&self, cx: &mut Cx) {
        let cxpass = &mut cx.passes[self.pass_id()];
        cxpass.color_textures.truncate(0);
    }
    
    pub fn add_color_texture(&self, cx: &mut Cx, texture: &Texture, clear_color: PassClearColor) {
        let cxpass = &mut cx.passes[self.pass_id()];
        cxpass.color_textures.push(CxPassColorTexture {
            texture: texture.clone(),
            clear_color: clear_color
        })
    }
    
    pub fn set_color_texture(&self, cx: &mut Cx, texture: &Texture, clear_color: PassClearColor) {
        let cxpass = &mut cx.passes[self.pass_id()];
        if cxpass.color_textures.len()!=0{
            cxpass.color_textures[0] = CxPassColorTexture {
                texture: texture.clone(),
                clear_color: clear_color
            }
        }
        else{
            cxpass.color_textures.push(CxPassColorTexture {
                texture: texture.clone(),
                clear_color: clear_color
            })
        }
    }
        
    pub fn set_depth_texture(&self, cx: &mut Cx, texture: &Texture, clear_depth: PassClearDepth) {
        let cxpass = &mut cx.passes[self.pass_id()];
        cxpass.depth_texture = Some(texture.clone());
        cxpass.clear_depth = clear_depth;
    }
    
    pub fn set_debug(&mut self, cx: &mut Cx, debug: bool) {
        let cxpass = &mut cx.passes[self.pass_id()];
        cxpass.debug = debug;
    }
    
        
    pub fn set_dpi_factor(&mut self, cx: &mut Cx, dpi: f64) {
        let cxpass = &mut cx.passes[self.pass_id()];
        cxpass.dpi_factor = Some(dpi);
    }
    
}

#[derive(Clone)]
pub enum PassClearColor {
    InitWith(Vec4),
    ClearWith(Vec4)
}

impl Default for PassClearColor {
    fn default() -> Self {
        Self::ClearWith(Vec4::default())
    }
}

#[derive(Clone)]
pub enum PassClearDepth {
    InitWith(f32),
    ClearWith(f32)
}

#[derive(Clone)]
pub struct CxPassColorTexture {
    pub clear_color: PassClearColor,
    pub texture: Texture
}

#[derive(Default, Clone)]
#[repr(C)]
pub struct PassUniforms {
    pub camera_projection: Mat4,
    pub camera_projection_r: Mat4,
    pub camera_view: Mat4,
    pub camera_view_r: Mat4,
    pub depth_projection: Mat4,
    pub depth_projection_r: Mat4,
    pub depth_view: Mat4,
    pub depth_view_r: Mat4,
    pub camera_inv: Mat4,
    pub dpi_factor: f32,
    pub dpi_dilate: f32,
    pub time: f32,
    pub pad2: f32
}

impl PassUniforms {
    pub fn as_slice(&self) -> &[f32; std::mem::size_of::<PassUniforms>() >> 2] {
        unsafe {std::mem::transmute(self)}
    }
}


#[derive(Clone)]
pub enum CxPassRect {
    Area(Area),
    AreaOrigin(Area, DVec2),
    Size(DVec2)
}

#[derive(Clone)]
pub struct CxPass {
    pub debug: bool,
    pub debug_name: String,
    pub color_textures: Vec<CxPassColorTexture>,
    pub depth_texture: Option<Texture>,
    pub clear_depth: PassClearDepth,
    pub dont_clear: bool,
    pub depth_init: f64,
    pub clear_color: Vec4,
    pub dpi_factor: Option<f64>,
    pub main_draw_list_id: Option<DrawListId>,
    pub parent: CxPassParent,
    pub(crate) tracked_redraw: bool,
    pub(crate) damage_epoch: u64,
    pub(crate) texture_history: Option<Box<crate::offscreen::TextureHistory>>,
    pub pass_rect: Option<CxPassRect>,
    pub view_shift: DVec2,
    pub view_scale: DVec2,
    pub pass_uniforms: PassUniforms,
    pub zbias_step: f32,
    pub os: CxOsPass,
}

impl Default for CxPass {
    fn default() -> Self {
        CxPass {
            debug: false,
            dont_clear: false,
            debug_name: String::new(),
            zbias_step: 0.001,
            pass_uniforms: PassUniforms::default(),
            color_textures: Vec::new(),
            depth_texture: None,
            dpi_factor: None,
            clear_depth: PassClearDepth::ClearWith(1.0),
            clear_color: Vec4::default(),
            depth_init: 1.0,
            main_draw_list_id: None,
            view_shift: dvec2(0.0,0.0),
            view_scale: dvec2(1.0,1.0),
            parent: CxPassParent::None,
            tracked_redraw: false,
            damage_epoch: 0,
            texture_history: None,
            pass_rect: None,
            os: CxOsPass::default()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum CxPassParent {
    Xr,
    Window(WindowId),
    Pass(PassId),
    #[default]
    None
}

impl CxPass {
    pub fn set_time(&mut self, time: f32) {
        self.pass_uniforms.time = time;
    }
    
    pub fn set_dpi_factor(&mut self, dpi_factor: f64) {
        let dpi_dilate = (2. - dpi_factor).max(0.).min(1.);
        self.pass_uniforms.dpi_factor = dpi_factor as f32;
        self.pass_uniforms.dpi_dilate = dpi_dilate as f32;
    }
    
    pub fn set_ortho_matrix(&mut self, offset: DVec2, size: DVec2) {
        
        let offset = offset + self.view_shift;
        let size = size * self.view_scale;
        
        let ortho = Mat4::ortho(
            offset.x as f32,
            (offset.x + size.x) as f32,
            offset.y as f32,
            (offset.y + size.y) as f32,
            100.,
            -100.,
            1.0,
            1.0
        );
        self.pass_uniforms.camera_projection = ortho;
        self.pass_uniforms.camera_view = Mat4::identity();
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod pass_graph_tests {
    use super::*;
    use crate::{draw_list::DrawList, window::WindowHandle};

    fn drawable(cx: &mut Cx) -> (Pass, DrawList) {
        let pass = Pass::new(cx);
        let list = DrawList::new(cx);
        cx.passes[pass.pass_id()].main_draw_list_id = Some(list.id());
        cx.draw_lists[list.id()].pass_id = Some(pass.pass_id());
        (pass, list)
    }

    #[test]
    fn nested_producers_precede_consumers_regardless_of_slot_order() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let window = WindowHandle::new(&mut cx);
        let (root, _root_list) = drawable(&mut cx);
        let (leaf, _leaf_list) = drawable(&mut cx);
        let (middle, _middle_list) = drawable(&mut cx);
        window.set_pass(&mut cx, &root);
        leaf.set_pass_parent(&mut cx, &middle);
        middle.set_pass_parent(&mut cx, &root);
        let (root, leaf, middle) = (root.pass_id(), leaf.pass_id(), middle.pass_id());
        cx.repaint_pass(leaf);
        assert_eq!(cx.compute_pass_repaint_order().as_slice(), [leaf, middle, root]);
        assert!(cx.passes.is_dirty(root) && cx.passes.is_dirty(middle));

        cx.passes.clear_dirty(root);
        cx.passes.clear_dirty(middle);
        cx.passes[middle].main_draw_list_id = None;
        assert_eq!(cx.compute_pass_repaint_order().as_slice(), [leaf], "a clean, unbound parent stops propagation");
        cx.repaint_pass(middle);
        assert_eq!(cx.compute_pass_repaint_order().as_slice(), [leaf, middle, root], "explicit dirtiness still propagates");
    }

    #[test]
    fn pending_repaints_survive_partial_consumption_and_reparenting() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (a, _a_list) = drawable(&mut cx);
        let (b, _b_list) = drawable(&mut cx);
        let (child, _child_list) = drawable(&mut cx);
        let (idle, _idle_list) = drawable(&mut cx);
        child.set_pass_parent(&mut cx, &a);
        let id = child.pass_id();
        cx.passes.mark_drawn(a.pass_id());
        cx.passes.mark_drawn(id);
        cx.passes.mark_drawn(id);
        let first = cx.compute_pass_repaint_order();
        assert_eq!(first.as_slice(), [id, a.pass_id()]);
        assert!(!cx.passes[a.pass_id()].tracked_redraw);
        cx.passes.clear_dirty(a.pass_id());
        child.set_pass_parent(&mut cx, &b);
        assert_eq!(cx.compute_pass_repaint_order().as_slice(), [id, b.pass_id()]);
        assert_eq!(first.as_slice(), [id, a.pass_id()]);
        cx.passes.clear_dirty(id);
        assert!(cx.passes[id].tracked_redraw);
        cx.repaint_pass(id);
        cx.passes.mark_drawn(id);
        assert!(!cx.passes[id].tracked_redraw);
        cx.passes.clear_dirty(b.pass_id());
        cx.passes.clear_dirty(id);
        assert!(!cx.any_passes_dirty());
        cx.passes.mark_drawn(id);
        cx.repaint_pass(id);
        assert!(!cx.passes[id].tracked_redraw);
        assert!(!cx.passes.is_dirty(idle.pass_id()));
    }

    #[test]
    fn demo_repaints_bound_passes_once_and_keeps_atlases_first() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (xr, _xr_list) = drawable(&mut cx);
        xr.set_as_xr_pass(&mut cx);
        let (atlas, _atlas_list) = drawable(&mut cx);
        let _unbound = Pass::new(&mut cx);
        cx.demo_time_repaint = true;
        let order = cx.compute_pass_repaint_order();
        assert_eq!(order.as_slice(), [atlas.pass_id(), xr.pass_id()]);
        for &id in order.iter() {
            cx.passes.clear_dirty(id);
        }
        assert!(cx.compute_pass_repaint_order().is_empty());
    }

    #[test]
    fn subtree_invalidation_follows_reparenting_and_detachment() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (first, a) = drawable(&mut cx);
        let (second, b) = drawable(&mut cx);
        let (branch, c) = drawable(&mut cx);
        let (leaf, d) = drawable(&mut cx);
        branch.set_pass_parent(&mut cx, &first);
        leaf.set_pass_parent(&mut cx, &branch);
        cx.redraw_pass_and_child_passes(first.pass_id());
        assert_eq!(cx.new_draw_event.draw_lists_and_children(), [a.id(), c.id(), d.id()]);

        cx.new_draw_event.clear();
        cx.passes[branch.pass_id()].parent = CxPassParent::Pass(second.pass_id());
        cx.redraw_pass_and_parent_passes(leaf.pass_id());
        assert_eq!(cx.new_draw_event.draw_lists_and_children(), [d.id(), c.id(), b.id()]);
        cx.repaint_pass_and_child_passes(first.pass_id());
        assert!(cx.passes.is_dirty(first.pass_id()));
        assert!(!cx.passes.is_dirty(branch.pass_id()));
        cx.repaint_pass_and_child_passes(second.pass_id());
        assert!(cx.passes.is_dirty(branch.pass_id()) && cx.passes.is_dirty(leaf.pass_id()));

        cx.new_draw_event.clear();
        cx.passes[branch.pass_id()].parent = CxPassParent::None;
        cx.redraw_pass_and_child_passes(second.pass_id());
        assert_eq!(cx.new_draw_event.draw_lists_and_children(), [b.id()]);
    }

    #[test]
    fn dropped_slots_leave_the_live_set_before_cleanup_and_never_rebind() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let window = WindowHandle::new(&mut cx);
        let (parent, _parent_list) = drawable(&mut cx);
        window.set_pass(&mut cx, &parent);
        let retired: Vec<_> = (0..128).map(|_| Pass::new(&mut cx)).collect();
        let (child, _child_list) = drawable(&mut cx);
        child.set_pass_parent(&mut cx, &parent);
        let stale = cx.windows[window.window_id()].main_pass_id.unwrap();
        cx.repaint_pass(stale);
        assert_eq!(cx.compute_pass_repaint_order().as_slice(), [stale]);
        drop(retired);
        drop(parent);
        assert!(!cx.any_passes_dirty());
        assert!(cx.passes.id_iter().eq([child.pass_id()]));
        assert_eq!(cx.get_pass_window_id(child.pass_id()), None);

        let (replacement, _replacement_list) = drawable(&mut cx);
        assert_eq!(replacement.pass_id().0, stale.0);
        assert_ne!(replacement.pass_id(), stale);
        cx.repaint_pass(stale);
        cx.repaint_pass_and_child_passes(stale);
        cx.redraw_pass_and_child_passes(stale);
        assert!(!cx.any_passes_dirty());
        assert!(!cx.new_draw_event.will_redraw());
        cx.repaint_pass_and_child_passes(replacement.pass_id());
        assert!(!cx.passes.is_dirty(child.pass_id()));
        cx.passes.clear_dirty(stale);
        assert!(cx.passes.is_dirty(replacement.pass_id()));
        cx.passes.clear_dirty(replacement.pass_id());
        cx.repaint_pass(child.pass_id());
        assert_eq!(cx.compute_pass_repaint_order().as_slice(), [child.pass_id()]);
    }

    #[test]
    fn cycles_visit_each_reachable_pass_once_without_losing_dirty_branches() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (first, a) = drawable(&mut cx);
        let (second, b) = drawable(&mut cx);
        let (leaf, c) = drawable(&mut cx);
        let (other, _other_list) = drawable(&mut cx);
        first.set_pass_parent(&mut cx, &second);
        second.set_pass_parent(&mut cx, &first);
        leaf.set_pass_parent(&mut cx, &second);
        other.set_pass_parent(&mut cx, &other);
        cx.redraw_pass_and_parent_passes(leaf.pass_id());
        assert_eq!(cx.new_draw_event.draw_lists_and_children(), [c.id(), b.id(), a.id()]);
        cx.new_draw_event.clear();
        cx.redraw_pass_and_child_passes(first.pass_id());
        assert_eq!(cx.new_draw_event.draw_lists_and_children(), [a.id(), b.id(), c.id()]);
        cx.repaint_pass(first.pass_id());
        assert_eq!(cx.compute_pass_repaint_order().as_slice(), [second.pass_id(), first.pass_id()]);
        cx.repaint_pass_and_child_passes(second.pass_id());
        cx.repaint_pass_and_child_passes(other.pass_id());
        assert_eq!(cx.compute_pass_repaint_order().as_slice(), [leaf.pass_id(), second.pass_id(), first.pass_id(), other.pass_id()]);
        assert_eq!(cx.get_pass_window_id(leaf.pass_id()), None);
    }

    #[test]
    fn deep_chains_share_the_same_window_dpi_and_invalidation_path() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let window = WindowHandle::new(&mut cx);
        cx.windows[window.window_id()].is_created = true;
        cx.windows[window.window_id()].window_geom.dpi_factor = 2.0;
        let chain: Vec<_> = (0..256).map(|_| drawable(&mut cx)).collect();
        window.set_pass(&mut cx, &chain[0].0);
        for pair in chain.windows(2) {
            pair[1].0.set_pass_parent(&mut cx, &pair[0].0);
        }
        let leaf = chain.last().unwrap().0.pass_id();
        assert_eq!(cx.get_pass_window_id(leaf), Some(window.window_id()));
        assert_eq!(cx.get_delegated_dpi_factor(leaf), 2.0);
        cx.repaint_pass_and_child_passes(chain[0].0.pass_id());
        let order = cx.compute_pass_repaint_order();
        assert!(order.iter().copied().eq(chain.iter().rev().map(|(pass, _)| pass.pass_id())));
    }
}