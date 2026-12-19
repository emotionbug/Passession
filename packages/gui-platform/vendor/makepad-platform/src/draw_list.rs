use {
    std::{
        collections::{HashMap, VecDeque},
        hash::{DefaultHasher, Hash, Hasher},
    },
    crate::{
        DrawShaderPtr, SmallVec,
        makepad_live_compiler::{
            LiveId,
        },
        makepad_math::*,
        cx::Cx,
        os::{
            CxOsDrawCall,
            CxOsDrawList,
        },
        pass::PassId,
        id_pool::*,
        draw_shader::{
            CxDrawShaderOptions,
            CxDrawShaderMapping,
            CxDrawShader,
            DrawShader,
        },
        draw_vars::{
            DrawVars,
            DRAW_CALL_USER_UNIFORMS,
            DRAW_CALL_TEXTURE_SLOTS
        },
        texture::Texture,
        geometry::{GeometryId}
    }
};


#[derive(Debug)]
pub struct DrawList(PoolId);

impl DrawList{
    pub fn new(cx:&mut Cx)->Self{
        cx.draw_lists.alloc()
    }
}

#[derive(Clone, Debug, PartialEq, Copy, Hash, Ord, PartialOrd, Eq)]
pub struct DrawListId(usize, u64);

impl DrawListId{
    pub fn index(&self)->usize{self.0}
    pub fn generation(&self)->u64{self.1}
}

impl DrawList {
    pub fn id(&self) -> DrawListId {DrawListId(self.0.id, self.0.generation)}
}

/// Window overlay strata. Within a stratum, codeflow children paint after their owners.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum OverlayRank {
    #[default]
    Pane,
    Shell,
    Cursor,
}

#[derive(Default)]
pub struct CxDrawListPool {
    pool: IdPool<CxDrawList>,
    identity: std::cell::OnceCell<u64>,
    journal: Mutations,
    ancestry: Mutations,
    hit_areas: Mutations,
    captures: CaptureIndex,
    trim: Vec<usize>,
    idle_bytes: usize,
    #[cfg(any(target_os = "linux", target_os = "android", target_arch = "wasm32"))]
    pub(crate) retired: Vec<CxOsDrawCall>,
    // Reused for composition of each window's overlay.
    overlay_order: Vec<OverlayEntry>,
}

// The draw scheduler, hover resolver and presenters each consume a different
// interval. Losing history always asks the reader to revalidate, never skip.
#[derive(Default)]
struct Mutations {
    epoch: u64,
    observed: std::cell::Cell<u64>,
    recent: VecDeque<DrawListId>,
}

impl Mutations {
    const LIMIT: usize = 1024;

    fn epoch(&self) -> u64 {
        self.observed.set(self.epoch);
        self.epoch
    }

    fn since(&self, epoch: u64) -> Option<impl Iterator<Item = DrawListId> + '_> {
        let count = usize::try_from(self.epoch().checked_sub(epoch)?).ok()?;
        let start = self.recent.len().checked_sub(count)?;
        Some(self.recent.range(start..).copied())
    }

    fn record(&mut self, id: DrawListId) {
        if self.epoch != self.observed.get() && self.recent.back() == Some(&id) { return; }
        if self.recent.len() == Self::LIMIT { self.recent.pop_front(); }
        self.recent.push_back(id);
        self.epoch += 1;
    }
}

// A capture replays a source without changing its codeflow parent. Index
// only child-pass roots, never every edge of the window's paint tree.
#[derive(Default)]
struct CaptureIndex {
    roots: HashMap<DrawListId, (u64, SmallVec<[DrawListId; 1]>)>,
    readers: HashMap<DrawListId, SmallVec<[(DrawListId, usize); 1]>>,
}

impl CaptureIndex {
    fn remove(&mut self, root: DrawListId) {
        if self.roots.is_empty() { return; }
        if let Some((_, sources)) = self.roots.remove(&root) {
            for source in sources {
                if let Some(readers) = self.readers.get_mut(&source) {
                    readers.retain(|link| link.0 != root);
                    if readers.is_empty() { self.readers.remove(&source); }
                }
            }
        }
    }
}

const IDLE_BYTES: usize = 4 * 1024 * 1024;
const MAX_IDLE_LIST: usize = IDLE_BYTES / 8;

struct OverlayEntry {
    id: DrawListId,
    redraw_id: u64,
    first_child: Option<usize>,
    next: Option<usize>,
}
impl CxDrawListPool {
    pub fn pool_id(&self) -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        *self.identity.get_or_init(|| NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    pub fn slot_count(&self) -> usize { self.pool.pool.len() }

    pub fn mutation_epoch(&self) -> u64 { self.journal.epoch() }

    pub fn mutations_since(&self, epoch: u64) -> Option<impl Iterator<Item = DrawListId> + '_> {
        self.journal.since(epoch)
    }

    pub(crate) fn ancestry_epoch(&self) -> u64 { self.ancestry.epoch() }

    pub(crate) fn ancestry_since(&self, epoch: u64) -> Option<impl Iterator<Item = DrawListId> + '_> {
        self.ancestry.since(epoch)
    }

    pub(crate) fn hit_epoch(&self) -> (u64, u64) {
        (self.journal.epoch(), self.hit_areas.epoch())
    }

    pub(crate) fn hits_since(&self, epoch: (u64, u64)) -> Option<impl Iterator<Item = DrawListId> + '_> {
        Some(self.journal.since(epoch.0)?.chain(self.hit_areas.since(epoch.1)?))
    }

    // A replay renews the parent's attachment stamp but does not repaint
    // the list. Only an actual move changes the input or redraw ancestry.
    pub fn attach(&mut self, id: DrawListId, pass: PassId, parent: Option<DrawListId>, stamp: u64) {
        let list = self.render_list_mut(id);
        let moved = list.codeflow_parent_id != parent;
        let changed = moved || list.pass_id != Some(pass);
        list.codeflow_parent_redraw_id = stamp;
        if !changed { return; }
        list.pass_id = Some(pass);
        list.codeflow_parent_id = parent;
        if moved { self.ancestry.record(id); }
        self.hit_areas.record(id);
    }

    pub fn rect_areas_mut(&mut self, id: DrawListId) -> &mut Vec<CxRectArea> {
        self.hit_areas.record(id);
        &mut self.render_list_mut(id).rect_areas
    }

    /// Paint and instance edits can change hit testing, but not codeflow.
    pub fn paint_mut(&mut self, id: DrawListId) -> &mut CxDrawList {
        self.journal.record(id);
        self.pool.pool[id.0].queue_trim(id.0, &mut self.trim);
        self.render_list_mut(id)
    }

    pub fn index_capture(&mut self, root: DrawListId) {
        let items = &self.pool.pool[root.0].item.draw_items;
        let revision = items.paint_revision();
        if self.captures.roots.get(&root).is_some_and(|link| link.0 == revision) { return; }
        self.captures.remove(root);
        let mut sources = SmallVec::new();
        for slot in 0..items.len() {
            if let Some(id) = items[slot].sub_list() {
                self.captures.readers.entry(id).or_default().push((root, slot));
                sources.push(id);
            }
        }
        if !sources.is_empty() {
            self.captures.roots.insert(root, (revision, sources));
        }
    }

    pub fn captures_of(&self, source: DrawListId) -> impl Iterator<Item = (DrawListId, PassId)> + '_ {
        self.captures.readers.get(&source).into_iter().flatten().filter_map(move |&(root, slot)| {
            let list = self.checked_index(root)?;
            // release() may clear the root before its next pass, or a layer
            // may detach this slot without repainting the rest of the list.
            if slot >= list.draw_items.len() || list.draw_items[slot].sub_list() != Some(source) {
                return None;
            }
            Some((root, list.pass_id?))
        })
    }

    pub fn alloc(&mut self) -> DrawList {
        let id = self.pool.alloc();
        if id.generation != 0 {
            // A new owner can reuse the backing buffers, not their paint or viewport.
            let old = DrawListId(id.id, id.generation - 1);
            self.journal.record(old);
            self.ancestry.record(old);
            self.captures.remove(old);
            let list = &mut self.pool.pool[id.id];
            list.queue_trim(id.id, &mut self.trim);
            list.released = false;
            list.clear_draw_items(0);
            list.draw_list_uniforms = CxDrawListUniforms::default();
            list.draw_list_has_clip = false;
            list.pass_id = None;
            list.codeflow_parent_id = None;
            list.codeflow_parent_redraw_id = 0;
            list.overlay_rank = OverlayRank::default();
            list.overlay_order_index = 0;
            list.debug_id = LiveId::default();
        }
        self.pool.pool[id.id].id = Some(DrawListId(id.id, id.generation));
        DrawList(id)
    }

    pub(crate) fn release_unused(&mut self) {
        self.pool.for_each_newly_freed_slot(|slot, list| {
            // The pool generation doesn't advance until the next allocation.
            let id = list.id.expect("allocated draw list");
            self.journal.record(id);
            self.ancestry.record(id);
            self.captures.remove(id);
            list.released = true;
            list.clear_draw_items(0);
            list.pass_id = None;
            list.codeflow_parent_id = None;
            list.queue_trim(slot, &mut self.trim);
        });
        // Only examine the unused tail of lists touched since the previous
        // draw. Small slots stay warm, but a closed session cannot pin its peak.
        for index in self.trim.drain(..) {
            let list = &mut self.pool.pool[index].item;
            list.trim_queued = false;
            self.idle_bytes -= std::mem::take(&mut list.idle_bytes);
            let limit = MAX_IDLE_LIST.min(IDLE_BYTES - self.idle_bytes);
            let items = &mut list.draw_items;
            let mut keep = items.used;
            for item in &items.buffer[items.used..] {
                let size = std::mem::size_of::<CxDrawItem>() + item.instance_bytes();
                if list.idle_bytes + size > limit { break; }
                list.idle_bytes += size;
                keep += 1;
            }
            self.idle_bytes += list.idle_bytes;
            if keep < items.buffer.len() {
                #[cfg(any(target_os = "linux", target_os = "android", target_arch = "wasm32"))]
                for item in &mut items.buffer[keep..] {
                    if item.os.instance_bytes() != 0 {
                        self.retired.push(std::mem::take(&mut item.os));
                    }
                }
                items.buffer.truncate(keep);
                if items.buffer.capacity() > keep * 4 { items.buffer.shrink_to_fit(); }
            }
            if list.released {
                if list.rect_areas.capacity() > 256 { list.rect_areas = Vec::new(); }
                if items.materials.capacity() > 128 { items.materials = HashMap::new(); }
                if items.call_heads.capacity() > 128 { items.call_heads = HashMap::new(); }
                if items.pending_materials.capacity() > 128 { items.pending_materials = Vec::new(); }
            }
        }
    }

    pub(crate) fn instance_memory(&self) -> (usize, usize, usize) {
        let mut cpu = 0;
        let mut gpu = 0;
        for list in &self.pool.pool {
            for item in &list.draw_items.buffer {
                cpu += item.cpu_bytes();
                gpu += item.os.instance_bytes();
            }
        }
        (cpu, gpu, self.idle_bytes)
    }

    #[cfg(any(
        target_os = "android",
        target_arch = "wasm32",
        all(target_os = "linux", not(any(linux_direct, target_env = "ohos")))
    ))]
    pub(crate) fn invalidate_gl_resources(&mut self) {
        self.retired.clear();
        for list in &mut self.pool.pool {
            list.os = Default::default();
            // Include unused entries: subsequent draws can reuse these slots.
            for item in &mut list.draw_items.buffer {
                item.os = Default::default();
                if let Some(call) = item.kind.draw_call_mut() {
                    call.uniforms_dirty = true;
                }
            }
        }
    }
    
    pub fn checked_index(&self, index: DrawListId)->Option<&CxDrawList>{
        let d = self.pool.pool.get(index.0)?;
        (d.generation == index.1 && !d.released).then_some(&d.item)
    }

    /// Preserve a retained overlay's slot unless the caller explicitly raises
    /// it. Searching through unrelated children must not invalidate their paint.
    pub fn store_overlay(&mut self, overlay: DrawListId, redraw: u64, child: DrawListId, last: bool) {
        let items = &self[overlay].draw_items;
        let len = items.len();
        let mut empty = None;
        let mut prior = None;
        for i in 0..len {
            if items[i].sub_list() == Some(child) {
                if !last { return; }
                if i + 1 == len {
                    self.render_list_mut(overlay).draw_items.render_item_mut(i).redraw_id = redraw;
                    return;
                }
                prior = Some(i);
                break;
            }
            if !last && empty.is_none() && items[i].is_empty() { empty = Some(i); }
        }
        if last && len > 0 && items[len - 1].is_empty() { empty = Some(len - 1); }

        let list = self.paint_mut(overlay);
        if let Some(i) = prior { list.draw_items[i].kind = CxDrawKind::Empty; }
        if let Some(i) = empty {
            let item = &mut list.draw_items[i];
            item.kind = CxDrawKind::SubList(child);
            item.redraw_id = redraw;
        } else {
            list.append_sub_list(redraw, child);
        }
    }

    /// Turns overlay submissions into paint order: ranks first, then a stable traversal
    /// of each rank's codeflow forest. A renewed ancestor brings its cached descendants
    /// with it. An overlay can raise its own rank but cannot paint below an ancestor.
    pub fn compose_overlays(&mut self, overlay: DrawListId, root: DrawListId) {
        self.overlay_order.clear();
        let Some(list) = self.checked_index(overlay) else { return; };
        let len = list.draw_items.len();
        for i in 0..len {
            let item = &self[overlay].draw_items[i];
            let Some(id) = item.sub_list().filter(|&id| self.checked_index(id).is_some()) else {
                continue;
            };
            let redraw_id = item.redraw_id;
            self.pool.pool[id.0].overlay_order_index = self.overlay_order.len();
            self.overlay_order.push(OverlayEntry {
                id,
                redraw_id,
                first_child: None,
                next: None,
            });
        }

        let mut ranks = [None; OverlayRank::Cursor as usize + 1];
        // Link in reverse submission order so siblings and unrelated roots keep their order.
        for index in (0..self.overlay_order.len()).rev() {
            let id = self.overlay_order[index].id;
            let Some((parent, rank)) = self.overlay_position(id, root) else {
                continue; // A detached subtree can keep unchanged paint IDs internally.
            };
            let first = match parent {
                Some(parent) => &mut self.overlay_order[parent].first_child,
                None => &mut ranks[rank as usize],
            };
            let next = first.replace(index);
            self.overlay_order[index].next = next;
        }

        let mut written = 0;
        for first in ranks {
            self.write_overlay_branch(overlay, first, &mut written);
        }
        if written < len {
            self.paint_mut(overlay).draw_items.retain_sub_list_prefix(written);
        }
    }

    fn overlay_position(
        &self,
        id: DrawListId,
        root: DrawListId,
    ) -> Option<(Option<usize>, OverlayRank)> {
        let rank = self[id].overlay_rank;
        let mut ancestor_rank = OverlayRank::Pane;
        let mut closest = None;
        let mut current = id;
        for _ in 0..self.pool.pool.len() {
            let list = self.checked_index(current)?;
            let parent_id = list.codeflow_parent_id?;
            let parent = self.checked_index(parent_id)?;
            if list.codeflow_parent_redraw_id != parent.redraw_id {
                return None;
            }
            if parent_id == root {
                return Some((
                    if rank <= ancestor_rank { closest } else { None },
                    rank.max(ancestor_rank),
                ));
            }
            let index = parent.overlay_order_index;
            if self.overlay_order.get(index).is_some_and(|entry| entry.id == parent_id) {
                closest = closest.or(Some(index));
                ancestor_rank = ancestor_rank.max(parent.overlay_rank);
            }
            current = parent_id;
        }
        None
    }

    fn write_overlay_branch(
        &mut self,
        overlay: DrawListId,
        mut next: Option<usize>,
        written: &mut usize,
    ) {
        while let Some(index) = next {
            let OverlayEntry { id, redraw_id, first_child, next: sibling } = self.overlay_order[index];
            if self[overlay].draw_items[*written].sub_list() != Some(id) {
                let item = &mut self.paint_mut(overlay).draw_items[*written];
                item.kind = CxDrawKind::SubList(id);
                item.redraw_id = redraw_id;
            }
            *written += 1;
            self.write_overlay_branch(overlay, first_child, written);
            next = sibling;
        }
    }
}

impl std::ops::Index<DrawListId> for CxDrawListPool {
    
    type Output = CxDrawList;
    fn index(&self, index: DrawListId) -> &Self::Output {
        let d = &self.pool.pool[index.0];
        if d.generation != index.1 {
            error!("Drawlist id generation wrong index: {} current gen:{} in pointer:{}", index.0, d.generation, index.1)
        }
        &d.item
    }
}

impl std::ops::IndexMut<DrawListId> for CxDrawListPool {
    fn index_mut(&mut self, index: DrawListId) -> &mut Self::Output {
        // A raw mutable borrow can change any field, including the parent.
        self.ancestry.record(index);
        self.paint_mut(index)
    }
}

impl CxDrawListPool {
    /// Only publish an edit after comparing the actual shader bytes. The
    /// closure reports (instance, uniform); only uniforms affect batching.
    pub(crate) fn update_inputs(&mut self, inst: &crate::area::InstanceArea,
        update: impl FnOnce(&mut InstanceBuffer, &mut [f32]) -> (bool, bool),
    ) -> bool {
        let index = inst.draw_item_id;
        let items = &mut self.render_list_mut(inst.draw_list_id).draw_items;
        let item = &mut items.buffer[index];
        let call = item.kind.draw_call_mut().unwrap();
        let (instances, uniforms) = update(item.instances.as_mut().unwrap(), &mut call.user_uniforms);
        if !instances && !uniforms { return false; }
        if instances {
            items.edit_item_mut(index).kind.draw_call_mut().unwrap().mark_instances_changed();
        }
        if uniforms {
            items[index].kind.draw_call_mut().unwrap().mark_uniforms_changed();
        }
        self.journal.record(inst.draw_list_id);
        true
    }

    // Backend-only writes never alter layout, paint inputs or ancestry.
    pub(crate) fn render_list_mut(&mut self, index: DrawListId) -> &mut CxDrawList {
        let d = &mut self.pool.pool[index.0];
        if d.generation != index.1 {
            error!("Drawlist id generation wrong {} {} {}", index.0, d.generation, index.1)
        }
        &mut d.item
        
    }
}


#[derive(Default, Clone)]
#[repr(C)]
pub struct CxDrawCallUniforms {
    pub draw_zbias: f32,
    pub pad1: f32,
    pub pad2: f32,
    pub pad3: f32,
}


impl CxDrawCallUniforms {
    pub fn as_slice(&self) -> &[f32; std::mem::size_of::<CxDrawCallUniforms>() / std::mem::size_of::<f32>()] {
        unsafe {std::mem::transmute(self)}
    }
    /*
    pub fn get_local_scroll(&self) -> Vec4 {
        self.draw_scroll
    }*/
    
    pub fn set_zbias(&mut self, zbias: f32) {
        self.draw_zbias = zbias;
    }
    /*
    pub fn set_clip(&mut self, clip: (Vec2, Vec2)) {
        self.draw_clip_x1 = clip.0.x;
        self.draw_clip_y1 = clip.0.y;
        self.draw_clip_x2 = clip.1.x;
        self.draw_clip_y2 = clip.1.y;
    }
    
    pub fn set_local_scroll(&mut self, scroll: Vec2, local_scroll: Vec2, options: &CxDrawShaderOptions) {
        self.draw_scroll.x = scroll.x;
        if !options.no_h_scroll {
            self.draw_scroll.x += local_scroll.x;
        }
        self.draw_scroll.y = scroll.y;
        if !options.no_v_scroll {
            self.draw_scroll.y += local_scroll.y;
        }
        self.draw_scroll.z = local_scroll.x;
        self.draw_scroll.w = local_scroll.y;
    }*/
}
 
pub enum CxDrawKind{
    SubList(DrawListId),
    DrawCall(CxDrawCall),
    Empty
}

/// Keep the largest hole between writes. A cursor and a distant selection
/// should not upload the document between them, nor issue a command per glyph.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct InstanceChanges {
    spans: [(usize, usize); 2],
}

impl InstanceChanges {
    pub(crate) fn include(&mut self, start: usize, end: usize) {
        if start >= end { return; }
        let [mut a, mut b] = self.spans;
        let mut c = (start, end);
        if a.1 == 0 {
            self.spans[0] = c;
            return;
        }
        if b.1 == 0 {
            std::mem::swap(&mut b, &mut c);
        } else if c.0 < b.0 {
            std::mem::swap(&mut b, &mut c);
        }
        if b.0 < a.0 { std::mem::swap(&mut a, &mut b); }
        if c.1 != 0 {
            if b.0.saturating_sub(a.1) <= c.0.saturating_sub(b.1) {
                a.1 = a.1.max(b.1);
                b = c;
            } else {
                b.1 = b.1.max(c.1);
            }
        }
        if b.0 <= a.1 {
            a.1 = a.1.max(b.1);
            b = (0, 0);
        }
        self.spans = [a, b];
    }

    pub(crate) fn ranges(self) -> impl Iterator<Item = std::ops::Range<usize>> {
        self.spans.into_iter().filter(|&(_, end)| end != 0).map(|(start, end)| start..end)
    }

    pub(crate) fn is_empty(self) -> bool { self.spans[0].1 == 0 }

    pub(crate) fn intersects(self, start: usize, end: usize) -> bool {
        self.spans.iter().any(|&(a, b)| a < end && start < b)
    }

    /// A rotating buffer missed all writes since its last turn, not just the
    /// current frame's. A rebuild can also shorten the stream in the meantime.
    #[cfg(any(target_vendor = "apple", test))]
    pub(crate) fn for_slot(self, pending: &mut [Self], index: usize) -> Self {
        for slot in pending.iter_mut() {
            for (start, end) in self.spans { slot.include(start, end); }
        }
        std::mem::take(&mut pending[index])
    }

    pub(crate) fn for_buffer(self, len: usize, capacity: usize) -> (impl Iterator<Item = std::ops::Range<usize>>, usize) {
        let [(a, b), (c, d)] = self.spans;
        let (first, second, capacity) = if len > capacity || (capacity > 65536 && len < capacity / 4) {
            // Storage replacement invalidates every byte, even on shrink.
            (0..len, 0..0, len.next_power_of_two())
        } else if d != 0 && c.saturating_sub(b) <= 64 {
            // A second upload is not worth saving at most 256 bytes.
            (a..d.min(len), 0..0, capacity)
        } else {
            (a..b.min(len), c..d.min(len), capacity)
        };
        ([first, second].into_iter().filter(|range| !range.is_empty()), capacity)
    }
}

/// Rebuild over initialized storage in place. Only the written prefix is
/// exposed; comparisons against the old bytes need neither a second Vec nor
/// guesses based on allocation identity. Layout may still adjust these writes.
#[derive(Debug, Default)]
pub struct InstanceBuffer {
    values: Vec<f32>,
    len: usize,
    lineage: std::cell::Cell<u64>,
    observed: std::cell::Cell<usize>,
    base: u64,
    edits: InstanceChanges,
    // Presentation, culling and upload advance independently. In particular a
    // candidate that was never displayed can already have reached the GPU.
    uploaded: usize,
    uploaded_lineage: u64,
    uploads: std::cell::Cell<InstanceChanges>,
}

impl InstanceBuffer {
    pub fn extend_from_slice(&mut self, tail: &[f32]) {
        let start = self.len;
        let reused = tail.len().min(self.values.len() - start);
        if reused != 0 {
            let old = &mut self.values[start..start + reused];
            if crate::area::update_slots(old, &tail[..reused]) {
                self.record_edit(start, start + reused);
            }
        }
        if reused < tail.len() {
            self.values.extend_from_slice(&tail[reused..]);
            if start + reused < self.observed.get().max(self.uploaded) {
                self.record_edit(start + reused, start + tail.len());
            }
        }
        self.len += tail.len();
    }

    pub fn as_slice(&self) -> &[f32] { &self.values[..self.len] }

    pub fn clear(&mut self) { self.len = 0; }

    pub fn truncate(&mut self, len: usize) { self.len = self.len.min(len); }

    pub fn range_mut(&mut self, range: std::ops::Range<usize>) -> &mut [f32] {
        if !range.is_empty() { self.record_edit(range.start, range.end); }
        &mut self.values[..self.len][range]
    }

    fn record_edit(&mut self, start: usize, end: usize) {
        if start < self.observed.get() {
            if self.lineage.get() != 0 {
                self.base = self.lineage.replace(0);
                self.edits = InstanceChanges::default();
            }
            self.edits.include(start, end);
        }
        if start < self.uploaded {
            self.uploads.get_mut().include(start, end);
        }
    }

    pub fn update_field(&mut self, start: usize, stride: usize, count: usize, value: &[f32]) -> bool {
        let mut changed = false;
        for i in 0..count {
            let offset = start + i * stride;
            if crate::area::update_slots(&mut self.values[..self.len][offset..], value) {
                changed = true;
                self.record_edit(offset, offset + value.len());
            }
        }
        changed
    }

    pub(crate) fn lineage(&self) -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        if self.lineage.get() == 0 {
            self.lineage.set(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        }
        // Multiple presenters can still have longer baselines after truncation.
        self.observed.set(self.observed.get().max(self.len));
        self.lineage.get()
    }

    pub(crate) fn changes_since(&self, lineage: u64, len: usize) -> InstanceChanges {
        let mut changes = if lineage == self.lineage.get() {
            InstanceChanges::default()
        } else if lineage == self.base {
            self.edits
        } else {
            // A skipped generation or a different batch has no common proof.
            let mut all = InstanceChanges::default();
            all.include(0, self.len);
            all
        };
        changes.include(len, self.len);
        changes
    }

    pub(crate) fn refine_upload(&self, lineage: u64, len: usize, changes: InstanceChanges) {
        // Clip/align may have restored the original bytes. Only borrow the
        // presenter's exact diff if the GPU contains that very snapshot.
        if self.uploaded_lineage == lineage && self.uploaded == len {
            self.uploads.set(changes);
        }
    }
}

impl<T> Extend<T> for InstanceBuffer where Vec<f32>: Extend<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        self.values.truncate(self.len);
        self.values.extend(iter);
        self.record_edit(self.len, self.values.len());
        self.len = self.values.len();
    }
}

impl std::ops::Deref for InstanceBuffer {
    type Target = [f32];
    fn deref(&self) -> &Self::Target { self.as_slice() }
}

impl std::ops::DerefMut for InstanceBuffer {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.range_mut(0..self.len)
    }
}

pub struct CxDrawItem {
    pub redraw_id: u64,
    pub kind: CxDrawKind,
    // these values stick around to reduce buffer churn
    pub draw_item_id: usize,
    pub instances: Option<InstanceBuffer>,
    pub os: CxOsDrawCall
}

impl CxDrawItem {
    fn cpu_bytes(&self) -> usize {
        self.instances.as_ref().map_or(0, |data| data.values.capacity() * std::mem::size_of::<f32>())
    }

    fn instance_bytes(&self) -> usize { self.cpu_bytes() + self.os.instance_bytes() }
}

impl std::ops::Deref for  CxDrawItem {
    type Target = CxDrawKind;
    fn deref(&self) -> &Self::Target {&self.kind}
}

impl CxDrawKind{
    pub fn is_empty(&self)->bool{
        match self{
            CxDrawKind::Empty=>true,
            _=>false
        }
    }
    
    pub fn sub_list(&self)->Option<DrawListId>{
        match self{
            CxDrawKind::SubList(id)=>Some(*id),
            _=>None
        }
    }
    pub fn draw_call(&self)->Option<&CxDrawCall>{
        match self{
            CxDrawKind::DrawCall(call)=>Some(call),
            _=>None
        }
    }
    pub fn draw_call_mut(&mut self)->Option<&mut CxDrawCall>{
        match self{
            CxDrawKind::DrawCall(call)=>Some(call),
            _=>None
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
struct DrawGroup {
    shader_id: usize,
    generation: u64,
    ptr: DrawShaderPtr,
    group: LiveId,
    debug_id: Option<LiveId>,
}

impl DrawGroup {
    fn new(shader: DrawShader, options: &CxDrawShaderOptions) -> Self {
        Self {
            shader_id: shader.draw_shader_id,
            generation: shader.draw_shader_generation,
            ptr: shader.draw_shader_ptr,
            group: options.draw_call_group,
            debug_id: options.debug_id,
        }
    }
}

struct Material<'a> {
    geometry: Option<GeometryId>,
    uniforms: &'a [f32],
    textures: &'a [Option<Texture>],
}

impl Material<'_> {
    fn matches(&self, call: &CxDrawCall) -> bool {
        self.geometry == call.geometry_id
            && self.uniforms == &call.user_uniforms[..self.uniforms.len()]
            && self.textures.iter().zip(&call.texture_slots).all(|(a, b)| {
                a.as_ref().map(Texture::texture_id) == b.as_ref().map(Texture::texture_id)
            })
    }

    // A fingerprint selects candidates, never establishes equality. Follow
    // f32 equality: both zeros batch together and a NaN never batches.
    fn fingerprint(&self, group: &DrawGroup) -> Option<u64> {
        let mut hash = DefaultHasher::new();
        group.hash(&mut hash);
        self.geometry.hash(&mut hash);
        for &value in self.uniforms {
            if value.is_nan() { return None; }
            hash.write_u32(if value == 0.0 { 0 } else { value.to_bits() });
        }
        for texture in self.textures {
            texture.as_ref().map(Texture::texture_id).hash(&mut hash);
        }
        Some(hash.finish())
    }
}

#[derive(Clone, Copy)]
enum MaterialIndex {
    Single,
    Pending(Option<u64>),
    Indexed(Option<u64>),
}

pub struct CxDrawCall {
    pub draw_shader: DrawShader, // if shader_id changed, delete gl vao
    pub options: CxDrawShaderOptions,
    pub total_instance_slots: usize,
    pub draw_call_uniforms: CxDrawCallUniforms, // draw uniforms
    pub geometry_id: Option<GeometryId>,
    pub user_uniforms: [f32; DRAW_CALL_USER_UNIFORMS], // user uniforms
    pub texture_slots: [Option<Texture>; DRAW_CALL_TEXTURE_SLOTS],
    pub instance_dirty: bool,
    pub uniforms_dirty: bool,
    pub(crate) visual_revision: u64,
    uniform_count: usize,
    texture_count: usize,
    material_index: MaterialIndex,
}

impl CxDrawCall {
    pub fn new(mapping: &CxDrawShaderMapping, draw_vars: &DrawVars) -> Self {
        CxDrawCall {
            geometry_id: draw_vars.geometry_id,
            options: draw_vars.options.clone(),
            draw_shader: draw_vars.draw_shader.unwrap(),
            total_instance_slots: mapping.instances.total_slots,
            draw_call_uniforms: CxDrawCallUniforms::default(),
            user_uniforms: draw_vars.user_uniforms,
            texture_slots: draw_vars.texture_slots.clone(),
            instance_dirty: true,
            uniforms_dirty: true,
            visual_revision: 0,
            uniform_count: mapping.user_uniforms.total_slots,
            texture_count: mapping.textures.len(),
            material_index: MaterialIndex::Single,
        }
    }
}

impl CxDrawCall {
    /// Instance uploads and presentation are consumed independently (including by different passes).
    pub fn mark_instances_changed(&mut self) {
        self.instance_dirty = true;
        self.visual_revision = self.visual_revision.wrapping_add(1);
    }

    /// Only call after culling. Commit the CPU baseline after the backend
    /// writes the span; a discarded GPU resource needs the whole stream again.
    pub(crate) fn upload_instances(
        &mut self,
        instances: &mut InstanceBuffer,
        initialized: bool,
        write: impl FnOnce(&[f32], InstanceChanges),
    ) {
        let len = instances.len;
        if len == 0 { return; }
        let mut changes = instances.uploads.take();
        if !initialized {
            changes.include(0, len);
        } else if instances.uploaded > len {
            // A shorter draw still needs to publish its new logical length on WebGL.
            changes.include(len - 1, len);
        } else {
            changes.include(instances.uploaded, len);
        }
        // WebGL borrows the submitted slice until the command stream drains.
        if instances.values.capacity() > 65536 && len < instances.values.capacity() / 4 {
            instances.values.truncate(len);
            instances.values.shrink_to(len.next_power_of_two());
        }
        if !changes.is_empty() {
            write(instances.as_slice(), changes);
        }
        instances.uploaded = len;
        instances.uploaded_lineage = instances.lineage.get();
        self.instance_dirty = false;
    }

    pub fn mark_uniforms_changed(&mut self) {
        self.uniforms_dirty = true;
        self.visual_revision = self.visual_revision.wrapping_add(1);
    }
}

#[derive(Clone)]
#[repr(C)]
pub struct CxDrawListUniforms {
    pub view_transform: Mat4,
    pub view_clip: Vec4,
    pub view_shift: Vec2,
    pub pad1: f32,
    pub pad2: f32       
}

impl Default for CxDrawListUniforms{
    fn default()->Self{
        Self{
            view_transform: Mat4::identity(),
            view_clip: vec4(-100000.0, -100000.0, 100000.0, 100000.0),
            view_shift: vec2(0.0,0.0),
            pad1: 0.0,
            pad2: 0.0,
        }
    }
}

impl CxDrawListUniforms {
    pub fn as_slice(&self) -> &[f32; std::mem::size_of::<CxDrawListUniforms>() / std::mem::size_of::<f32>()] {
        unsafe {std::mem::transmute(self)}
    }
}

#[derive(Default)]
pub struct CxDrawItems {
    buffer: Vec<CxDrawItem>,
    used: usize,
    paint_revision: std::cell::Cell<u64>,
    call_heads: HashMap<DrawGroup, usize>,
    // Only groups with multiple calls need an index of their material variants.
    materials: HashMap<u64, SmallVec<[usize; 1]>>,
    pending_materials: Vec<usize>,
}

impl std::ops::Index<usize> for CxDrawItems {
    type Output = CxDrawItem;
    fn index(&self, index: usize) -> &Self::Output {
        &self.buffer[index]
    }
}

impl std::ops::IndexMut<usize> for CxDrawItems {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        *self.paint_revision.get_mut() = 0;
        let item = &mut self.buffer[index];
        // Area writes can hand out mutable slices. Recheck after the borrow
        // ends, once per touched call, only if another variant is requested.
        if let Some(call) = item.kind.draw_call_mut() {
            if let MaterialIndex::Indexed(key) = call.material_index {
                call.material_index = MaterialIndex::Pending(key);
                self.pending_materials.push(index);
            }
        }
        item
    }
}

impl CxDrawItems{
    pub fn len(&self)->usize{self.used}
    pub fn clear(&mut self){self.retain_sub_list_prefix(0)}

    // Allocate an identity once per observed paint, not per instance write.
    // Pass attachment and codeflow ancestry can change even on retained lists.
    pub(crate) fn paint_revision(&self) -> u64 {
        thread_local! {
            static NEXT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        }
        if self.paint_revision.get() == 0 {
            NEXT.with(|next| {
                next.set(next.get().wrapping_add(1));
                self.paint_revision.set(next.get());
            });
        }
        self.paint_revision.get()
    }

    // Field updates that don't affect material lookup, or that reindex via
    // IndexMut after determining that a uniform actually changed.
    pub(crate) fn edit_item_mut(&mut self, index: usize) -> &mut CxDrawItem {
        *self.paint_revision.get_mut() = 0;
        &mut self.buffer[index]
    }

    // Submission updates per-backend buffers, upload flags and depth bias.
    // None of those belong to the material used to find appendable calls.
    pub(crate) fn render_item_mut(&mut self, index: usize) -> &mut CxDrawItem {
        &mut self.buffer[index]
    }

    /// Instance-only writers cannot change the indexed material.
    pub fn instance_stream_mut(&mut self, index: usize) -> (&CxDrawCall, &mut Option<InstanceBuffer>) {
        let item = self.edit_item_mut(index);
        let call = item.kind.draw_call_mut().unwrap();
        call.mark_instances_changed();
        (call, &mut item.instances)
    }

    // Overlay composition rewrites the prefix with sublists only. Retire the
    // remaining paint (including texture handles), but keep instance and OS buffers.
    fn retain_sub_list_prefix(&mut self, len: usize) {
        *self.paint_revision.get_mut() = 0;
        for item in &mut self.buffer[len..self.used] {
            item.kind = CxDrawKind::Empty;
        }
        self.used = len;
        self.call_heads.clear();
        self.materials.clear();
        self.pending_materials.clear();
    }

    fn refresh_materials(&mut self) {
        for index in self.pending_materials.drain(..) {
            let call = self.buffer[index].kind.draw_call_mut().unwrap();
            let MaterialIndex::Pending(old) = call.material_index else { unreachable!() };
            let material = Material {
                geometry: call.geometry_id,
                uniforms: &call.user_uniforms[..call.uniform_count],
                textures: &call.texture_slots[..call.texture_count],
            };
            let key = material.fingerprint(&DrawGroup::new(call.draw_shader, &call.options));
            call.material_index = MaterialIndex::Indexed(key);
            if key == old { continue; }
            if let Some(old) = old {
                let slots = self.materials.get_mut(&old).unwrap();
                slots.remove(slots.binary_search(&index).unwrap());
                if slots.is_empty() { self.materials.remove(&old); }
            }
            if let Some(key) = key {
                // A write to an older call must not promote it over a newer match.
                let slots = self.materials.entry(key).or_default();
                let pos = slots.partition_point(|&slot| slot < index);
                slots.insert(pos, index);
            }
        }
    }

    pub fn push_item(&mut self, redraw_id: u64, mut kind:CxDrawKind)->&mut CxDrawItem{
        *self.paint_revision.get_mut() = 0;
        let draw_item_id = self.used;
        if let Some(call) = kind.draw_call_mut() {
            let group = DrawGroup::new(call.draw_shader, &call.options);
            if let Some(previous) = self.call_heads.insert(group, draw_item_id) {
                let prev = self.buffer[previous].kind.draw_call_mut().unwrap();
                if let MaterialIndex::Single = prev.material_index {
                    prev.material_index = MaterialIndex::Pending(None);
                    self.pending_materials.push(previous);
                }
                call.material_index = MaterialIndex::Pending(None);
                self.pending_materials.push(draw_item_id);
            }
        }
        if self.used >= self.buffer.len() {
            self.buffer.push(CxDrawItem {
                draw_item_id,
                redraw_id,
                instances: Some(InstanceBuffer::default()),
                os: CxOsDrawCall::default(),
                kind: kind,
            });
        }
        else{
            // reuse an older one, keeping all GPU resources attached
            let draw_item = &mut self.buffer[draw_item_id];
            draw_item.instances.as_mut().unwrap().clear();
            draw_item.kind = kind;
            draw_item.redraw_id = redraw_id;
        }
        self.used += 1;
        &mut self.buffer[draw_item_id]
    }
}

#[derive(Default)]
pub struct CxDrawList {
    pub debug_id: LiveId,
    id: Option<DrawListId>,
    idle_bytes: usize,
    trim_queued: bool,
    
    pub codeflow_parent_id: Option<DrawListId>, // the id of the parent we nest in, codeflow wise
    /// The parent's paint that last attached this list, including cached replays.
    pub codeflow_parent_redraw_id: u64,
    pub overlay_rank: OverlayRank,
    overlay_order_index: usize,
    
    pub redraw_id: u64,
    pub pass_id: Option<PassId>,
    
    pub draw_items: CxDrawItems,
    
    pub draw_list_uniforms: CxDrawListUniforms,
    pub draw_list_has_clip: bool,
    
    pub os: CxOsDrawList,
    pub rect_areas: Vec<CxRectArea>,
    released: bool,
}

pub struct CxRectArea{
    pub rect: Rect,
    pub draw_clip: (DVec2,DVec2)
}

impl CxDrawList {
    fn queue_trim(&mut self, slot: usize, trim: &mut Vec<usize>) {
        if !self.trim_queued && !self.draw_items.buffer.is_empty() {
            self.trim_queued = true;
            trim.push(slot);
        }
    }

/*
    pub fn intersect_clip(&mut self, clip: (Vec2, Vec2)) -> (Vec2, Vec2) {
        if !self.unclipped {
            let min_x = self.rect.pos.x - self.parent_scroll.x;
            let min_y = self.rect.pos.y - self.parent_scroll.y;
            let max_x = self.rect.pos.x + self.rect.size.x - self.parent_scroll.x;
            let max_y = self.rect.pos.y + self.rect.size.y - self.parent_scroll.y;
            
            let ret = (Vec2 {
                x: min_x.max(clip.0.x),
                y: min_y.max(clip.0.y)
            }, Vec2 {
                x: max_x.min(clip.1.x),
                y: max_y.min(clip.1.y)
            });
            self.clip_points = ret;
            ret
        }
        else {
            self.clip_points = clip;
            clip
        }
    }*/
    
    pub fn find_appendable_drawcall(&mut self, sh: &CxDrawShader, draw_vars: &DrawVars) -> Option<usize> {
        let shader = draw_vars.draw_shader?;
        let group = DrawGroup::new(shader, &draw_vars.options);
        let head = *self.draw_items.call_heads.get(&group)?;
        if sh.mapping.flags.draw_call_nocompare {
            return Some(head);
        }
        let material = Material {
            geometry: draw_vars.geometry_id,
            uniforms: &draw_vars.user_uniforms[..sh.mapping.user_uniforms.total_slots],
            textures: &draw_vars.texture_slots[..sh.mapping.textures.len()],
        };
        let newest = self.draw_items[head].draw_call()?;
        if material.matches(newest) {
            return Some(head);
        }
        if let MaterialIndex::Single = newest.material_index {
            return None;
        }
        let key = material.fingerprint(&group)?;
        self.draw_items.refresh_materials();
        self.draw_items.materials.get(&key)?.iter().rev().copied().find(|&index| {
            let call = self.draw_items[index].draw_call().unwrap();
            call.draw_shader == shader && call.options._appendable_drawcall(&draw_vars.options)
                && material.matches(call)
        })
    }

    pub fn append_draw_call(&mut self, redraw_id: u64, sh: &CxDrawShader, draw_vars: &DrawVars) -> &mut CxDrawItem {
        self.draw_items.push_item(
            redraw_id,
            CxDrawKind::DrawCall(CxDrawCall::new(&sh.mapping, draw_vars))
        )
    }
    
    pub fn clear_draw_items(&mut self, redraw_id: u64) {
        self.redraw_id = redraw_id;
        self.draw_items.clear();
        self.rect_areas.clear();
    }
    
    pub fn append_sub_list(&mut self, redraw_id: u64, sub_list_id: DrawListId) {
        // see if we need to add a new one
        self.draw_items.push_item(redraw_id, CxDrawKind::SubList(sub_list_id));
    }

    /// Omit a retained child from composition without discarding its paint or ancestry.
    pub fn detach_sub_list(&mut self, sub_list_id: DrawListId) {
        for index in (0..self.draw_items.len()).rev() {
            if self.draw_items[index].sub_list() == Some(sub_list_id) {
                self.draw_items[index].kind = CxDrawKind::Empty;
                return;
            }
        }
    }
    
    
    /*
    pub fn get_local_scroll(&self) -> Vec2 {
        let xs = if self.no_v_scroll {0.} else {self.snapped_scroll.x};
        let ys = if self.no_h_scroll {0.} else {self.snapped_scroll.y};
        Vec2 {x: xs, y: ys}
    }*/
    /*
    pub fn uniform_view_transform(&mut self, v: &Mat4) {
        //dump in uniforms
        self.draw_list_uniforms.view_transform = *v;
    }
    
    pub fn get_view_transform(&self) -> Mat4 {
        self.draw_list_uniforms.view_transform
    }*/
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        area::{Area, InstanceArea, RectArea},
        draw_shader::{DrawShaderTextureInput, DRAW_SHADER_INPUT_PACKING},
        texture::CxTexturePool,
        LiveFileId, LivePtr, ShaderTy,
    };

    #[test]
    fn retained_attaches_do_not_displace_paint_history_or_mask_moves() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let pass = crate::pass::Pass::new_with_name(&mut cx, "replay");
        let lists = &mut cx.draw_lists;
        let a = lists.alloc();
        let b = lists.alloc();
        let child = lists.alloc();
        let id = child.id();
        lists.attach(id, pass.pass_id(), Some(a.id()), 1);
        let paint = lists.mutation_epoch();
        let ancestry = lists.ancestry_epoch();
        let hit = lists.hit_epoch();
        for frame in 2..2048 {
            lists.attach(id, pass.pass_id(), Some(a.id()), frame);
            lists.attach(a.id(), pass.pass_id(), None, frame);
        }
        assert_eq!(lists[id].codeflow_parent_redraw_id, 2047);
        assert!(lists.mutations_since(paint).unwrap().next().is_none());
        assert!(lists.ancestry_since(ancestry).unwrap().next().is_none());
        assert!(!lists.hits_since(hit).unwrap().any(|list| list == id));
        let hit = lists.hit_epoch();
        lists.rect_areas_mut(id).push(CxRectArea { rect: Rect::default(), draw_clip: Default::default() });
        assert!(lists.hits_since(hit).unwrap().eq([id]));
        assert_eq!(lists.mutation_epoch(), paint);
        lists.attach(id, pass.pass_id(), Some(b.id()), 2048);
        assert!(lists.ancestry_since(ancestry).unwrap().eq([id]));
        assert_eq!(lists.mutation_epoch(), paint);
    }

    #[test]
    fn capture_readers_follow_replacement_detach_and_slot_reuse() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let pass = crate::pass::Pass::new_with_name(&mut cx, "capture");
        let lists = &mut cx.draw_lists;
        let a = lists.alloc();
        let b = lists.alloc();
        let root = lists.alloc();
        let id = root.id();
        lists.attach(id, pass.pass_id(), None, 1);
        lists[id].append_sub_list(1, a.id());
        lists.index_capture(id);
        assert!(lists.captures_of(a.id()).eq([(id, pass.pass_id())]));
        lists[id].clear_draw_items(2);
        lists[id].append_sub_list(2, b.id());
        lists.index_capture(id);
        assert!(lists.captures_of(a.id()).next().is_none());
        assert!(lists.captures_of(b.id()).eq([(id, pass.pass_id())]));
        lists[id].detach_sub_list(b.id());
        assert!(lists.captures_of(b.id()).next().is_none());
        drop(root);
        let next = lists.alloc();
        assert_eq!(next.id().index(), id.index());
        lists.attach(next.id(), pass.pass_id(), None, 3);
        lists[next.id()].append_sub_list(3, b.id());
        assert!(lists.captures_of(b.id()).next().is_none());
    }

    fn draw_fixture() -> (CxDrawShader, DrawVars) {
        let mut mapping = CxDrawShaderMapping::from_draw_shader_def(
            &Default::default(), Default::default(), DRAW_SHADER_INPUT_PACKING,
        );
        mapping.instances.total_slots = 4;
        mapping.rect_pos = Some(0);
        mapping.rect_size = Some(2);
        mapping.user_uniforms.total_slots = 1;
        mapping.textures.push(DrawShaderTextureInput { id: LiveId(1), ty: ShaderTy::Texture2D });
        let sh = CxDrawShader {
            class_prop: LiveId(0), type_name: LiveId(0), os_shader_id: None, mapping,
        };
        let vars = DrawVars {
            draw_shader: Some(DrawShader {
                draw_shader_generation: 0,
                draw_shader_id: 0,
                draw_shader_ptr: DrawShaderPtr(LivePtr::from_index(LiveFileId(0), 0, Default::default())),
            }),
            ..Default::default()
        };
        (sh, vars)
    }

    #[test]
    fn batching_uses_the_latest_live_match_within_the_shader_group() {
        let (mut sh, mut vars) = draw_fixture();
        let mut list = CxDrawList::default();
        list.append_draw_call(1, &sh, &vars);
        list.append_sub_list(1, DrawListId(0, 0));
        vars.user_uniforms[0] = 1.0;
        list.append_draw_call(1, &sh, &vars);
        vars.user_uniforms[0] = 0.0;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(0));
        list.append_draw_call(1, &sh, &vars);
        vars.set_draw_call_group(LiveId(9));
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), None);
        list.append_draw_call(1, &sh, &vars);
        vars.set_draw_call_group(LiveId(0));
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(3));

        let call = list.draw_items[3].kind.draw_call_mut().unwrap();
        call.user_uniforms[0] = 1.0;
        call.mark_uniforms_changed();
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(0));
        vars.user_uniforms[0] = 1.0;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(3));
        vars.user_uniforms[0] = 2.0;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), None);
        sh.mapping.flags.draw_call_nocompare = true;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(3));
        vars.options.debug_id = Some(LiveId(5));
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), None);
        vars.options.debug_id = None;
        vars.draw_shader.as_mut().unwrap().draw_shader_generation += 1;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), None);
    }

    #[test]
    fn batching_distinguishes_unbound_slots_and_rechecks_live_textures() {
        let (sh, mut vars) = draw_fixture();
        let mut textures = CxTexturePool::default();
        let a = textures.alloc(Default::default());
        let b = textures.alloc(Default::default());
        let mut list = CxDrawList::default();
        list.append_draw_call(1, &sh, &vars);
        vars.texture_slots[0] = Some(a.clone());
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), None);
        list.append_draw_call(1, &sh, &vars);
        vars.texture_slots[0] = None;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(0));
        vars.texture_slots[0] = Some(b.clone());
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), None);
        list.draw_items[1].kind.draw_call_mut().unwrap().texture_slots[0] = Some(b.clone());
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(1));
        assert!(a.is_unique());
        vars.texture_slots[0] = None;
        assert!(!b.is_unique());
        list.draw_items.clear();
        assert!(b.is_unique());
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), None);
        list.append_draw_call(2, &sh, &vars);
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(0));
    }

    #[test]
    fn replay_and_instance_updates_leave_materials_searchable_without_reindexing() {
        let (sh, mut vars) = draw_fixture();
        let mut list = CxDrawList::default();
        list.append_draw_call(1, &sh, &vars);
        vars.user_uniforms[0] = 1.0;
        list.append_draw_call(1, &sh, &vars);
        vars.user_uniforms[0] = 0.0;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(0));
        let call = list.draw_items.render_item_mut(0).kind.draw_call_mut().unwrap();
        call.draw_call_uniforms.set_zbias(0.1);
        call.instance_dirty = false;
        let (call, instances) = list.draw_items.instance_stream_mut(0);
        instances.as_mut().unwrap().extend([0.0, 1.0, 2.0, 3.0]);
        assert!(call.instance_dirty);
        assert!(list.draw_items.pending_materials.is_empty());
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(0));
        list.draw_items[0].kind.draw_call_mut().unwrap().user_uniforms[0] = 2.0;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), None);
    }

    #[test]
    fn batching_reindexes_materials_without_changing_submission_order() {
        let (sh, mut vars) = draw_fixture();
        let mut list = CxDrawList::default();
        let mut textures = CxTexturePool::default();
        let pages: [_; 8] = std::array::from_fn(|_| textures.alloc(Default::default()));
        for i in 0..64 {
            vars.texture_slots[0] = Some(pages[i % 8].clone());
            vars.user_uniforms[0] = (i / 8) as f32;
            assert_eq!(list.find_appendable_drawcall(&sh, &vars), None);
            list.append_draw_call(1, &sh, &vars);
        }
        for i in (0..64).rev() {
            vars.texture_slots[0] = Some(pages[i % 8].clone());
            vars.user_uniforms[0] = (i / 8) as f32;
            assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(i));
        }

        vars.user_uniforms[0] = -0.0;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(0));
        for index in [16, 8] {
            list.draw_items[index].kind.draw_call_mut().unwrap().user_uniforms[0] = 0.0;
        }
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(16));
        let geometry = crate::geometry::CxGeometryPool::default().alloc();
        list.draw_items[16].kind.draw_call_mut().unwrap().geometry_id = Some(geometry.geometry_id());
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(8));
        vars.geometry_id = Some(geometry.geometry_id());
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(16));

        vars.user_uniforms[0] = f32::NAN;
        list.draw_items[16].kind.draw_call_mut().unwrap().user_uniforms[0] = f32::NAN;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), None);
        vars.user_uniforms[0] = 0.0;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), None);
        list.draw_items[16].kind.draw_call_mut().unwrap().user_uniforms[0] = -0.0;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(16));
        list.draw_items[16].kind.draw_call_mut().unwrap().texture_slots[0] = None;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), None);
        vars.texture_slots[0] = None;
        assert_eq!(list.find_appendable_drawcall(&sh, &vars), Some(16));
    }

    #[test]
    fn release_and_reuse_drop_old_paint_without_retiring_a_new_owner() {
        let (sh, mut vars) = draw_fixture();
        let mut lists = CxDrawListPool::default();
        let root = lists.alloc();
        let overlay = lists.alloc();
        let child = lists.alloc();
        let stale = child.id();
        let texture = CxTexturePool::default().alloc(Default::default());
        vars.texture_slots[0] = Some(texture.clone());
        lists[stale].codeflow_parent_id = Some(root.id());
        lists[overlay.id()].append_sub_list(0, stale);
        let item = lists[stale].append_draw_call(0, &sh, &vars);
        item.instances.as_mut().unwrap().extend([1.0; 4]);
        let storage = item.instances.as_ref().unwrap().as_ptr();
        vars.texture_slots[0] = None;
        drop(child);
        lists.release_unused();
        assert!(texture.is_unique());
        assert!(lists.checked_index(stale).is_none());
        lists.compose_overlays(overlay.id(), root.id());
        assert_eq!(lists[overlay.id()].draw_items.len(), 0);

        let replacement = lists.alloc();
        assert_eq!(stale.index(), replacement.id().index());
        assert_ne!(stale.generation(), replacement.id().generation());
        assert!(lists.checked_index(stale).is_none());
        let item = lists[replacement.id()].append_draw_call(1, &sh, &vars);
        assert_eq!(item.instances.as_ref().unwrap().as_ptr(), storage);
        assert!(item.instances.as_ref().unwrap().is_empty());
        drop(replacement);
        let fresh = lists.alloc();
        vars.texture_slots[0] = Some(texture.clone());
        lists[fresh.id()].append_draw_call(2, &sh, &vars);
        vars.texture_slots[0] = None;
        lists.release_unused();
        assert!(!texture.is_unique());
        assert_eq!(lists.checked_index(fresh.id()).unwrap().draw_items.len(), 1);
    }

    #[test]
    fn idle_budget_releases_oversize_tails_without_discarding_live_instances() {
        let (sh, vars) = draw_fixture();
        let mut lists = CxDrawListPool::default();
        let root = lists.alloc();
        let id = root.id();
        lists[id].append_draw_call(1, &sh, &vars).instances.as_mut().unwrap().extend([1.0; 4]);
        lists[id].append_draw_call(1, &sh, &vars).instances.as_mut().unwrap()
            .extend(std::iter::repeat_n(2.0, MAX_IDLE_LIST / 4));
        lists.release_unused();
        assert!(lists.instance_memory().0 > MAX_IDLE_LIST);
        lists[id].clear_draw_items(2);
        lists[id].append_draw_call(2, &sh, &vars).instances.as_mut().unwrap().extend([3.0; 4]);
        lists.release_unused();
        assert_eq!(lists[id].draw_items[0].instances.as_ref().unwrap().as_slice(), &[3.0; 4]);
        assert!(lists.instance_memory().0 < MAX_IDLE_LIST);
        drop(root);
        lists.release_unused();
        assert!(lists.idle_bytes > 0);
        let next = lists.alloc();
        lists[next.id()].append_draw_call(3, &sh, &vars);
        lists.release_unused();
        assert_eq!(lists.idle_bytes, 0);
    }

    // Apply just the planned transfers to independent storage. Uninitialized
    // slots expose a partial first write or a lost prefix after reallocation.
    fn apply_upload(
        gpu: &mut Vec<f32>, data: &[f32], changes: InstanceChanges,
    ) -> std::ops::Range<usize> {
        let (ranges, capacity) = changes.for_buffer(data.len(), gpu.len());
        if capacity != gpu.len() {
            *gpu = vec![f32::NAN; capacity];
        }
        let mut span = data.len()..0;
        for range in ranges {
            span.start = span.start.min(range.start);
            span.end = range.end;
            gpu[range.clone()].copy_from_slice(&data[range]);
        }
        assert!(gpu.iter().zip(data).all(|(a, b)| a.to_bits() == b.to_bits()));
        span
    }

    fn upload(item: &mut CxDrawItem, gpu: &mut Vec<f32>) -> Option<std::ops::Range<usize>> {
        let mut written = None;
        let call = item.kind.draw_call_mut().unwrap();
        call.upload_instances(item.instances.as_mut().unwrap(), !gpu.is_empty(), |data, changes| {
            written = Some(apply_upload(gpu, data, changes));
        });
        written
    }

    #[test]
    fn instance_upload_merges_retained_fields_until_submission() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (mut sh, mut vars) = draw_fixture();
        let alpha = LiveId(12);
        sh.mapping.instances.push(alpha, ShaderTy::Float, None);
        cx.draw_shaders.shaders.push(sh);
        let pass = crate::pass::Pass::new_with_name(&mut cx, "instances");
        let list = cx.draw_lists.alloc();
        let id = list.id();
        cx.draw_lists[id].pass_id = Some(pass.pass_id());
        cx.draw_lists[id].clear_draw_items(7);
        let item = cx.draw_lists[id].append_draw_call(7, &cx.draw_shaders[0], &vars);
        let mut gpu = Vec::new();
        for row in 0..5 {
            let opacity = if row == 2 { 1.0 } else { 0.5 };
            item.instances.as_mut().unwrap().extend_from_slice(&[3., 4., 10., 20., opacity]);
        }
        assert_eq!(upload(item, &mut gpu), Some(0..25));
        let area = Area::Instance(InstanceArea {
            draw_list_id: id, draw_item_id: 0, redraw_id: 7, instance_offset: 5, instance_count: 3,
        });
        let submit = |cx: &mut Cx, gpu: &mut Vec<f32>| upload(cx.draw_lists[id].draw_items.render_item_mut(0), gpu);
        assert!(area.set_shader_field(&mut cx, alpha, ShaderTy::Float, &[0.5]));
        assert_eq!(submit(&mut cx, &mut gpu), Some(14..15));
        let lineage = cx.draw_lists[id].draw_items[0].instances.as_ref().unwrap().lineage();
        assert!(area.set_shader_field(&mut cx, alpha, ShaderTy::Float, &[0.5]));
        assert_eq!(submit(&mut cx, &mut gpu), None);
        assert_eq!(cx.draw_lists[id].draw_items[0].instances.as_ref().unwrap().lineage(), lineage);

        // Several samples can be culled before a later repair reaches the call.
        vars.area = area;
        let mut rect = area.rect(&cx);
        rect.pos.x = 9.0;
        vars.update_rect(&mut cx, rect);
        let field = area.get_write_ref(&mut cx, alpha, ShaderTy::Float, "test").unwrap();
        field.buffer[(field.repeat - 1) * field.stride] = 0.75;
        assert_eq!(submit(&mut cx, &mut gpu), Some(5..20));
        assert_eq!((gpu[5], gpu[10], gpu[15], gpu[19]), (9.0, 9.0, 9.0, 0.75));

        vars.var_instance_slots = 5;
        vars.var_instance_start = vars.var_instances.len() - 5;
        vars.var_instances[vars.var_instance_start + 4] = 0.25;
        vars.update_instance_area_value(&mut cx, &[alpha]);
        assert_eq!(submit(&mut cx, &mut gpu), Some(9..20));
        assert_eq!((gpu[4], gpu[9], gpu[14], gpu[19], gpu[24]), (0.5, 0.25, 0.25, 0.25, 0.5));
    }

    #[test]
    fn instance_upload_appends_only_to_a_valid_prefix() {
        let (sh, vars) = draw_fixture();
        let mut list = CxDrawList::default();
        let item = list.append_draw_call(1, &sh, &vars);
        let mut gpu = Vec::new();
        item.instances.as_mut().unwrap().extend([1.0; 12]);
        assert_eq!(upload(item, &mut gpu), Some(0..12));

        let (_, stream) = list.draw_items.instance_stream_mut(0);
        let mut batch = stream.take().unwrap();
        batch.extend_from_slice(&[2.0; 4]);
        batch.range_mut(12..16)[1] = 3.0;
        let _ = batch.lineage();
        *stream = Some(batch);
        assert_eq!(upload(list.draw_items.render_item_mut(0), &mut gpu), Some(12..16));
        assert_eq!(gpu[13], 3.0);

        // Outgrow the allocation, then lose the resource with a clean CPU stream.
        let (_, stream) = list.draw_items.instance_stream_mut(0);
        stream.as_mut().unwrap().extend_from_slice(&[4.0; 4]);
        let item = list.draw_items.render_item_mut(0);
        assert_eq!(upload(item, &mut gpu), Some(0..20));
        gpu.clear();
        assert_eq!(upload(item, &mut gpu), Some(0..20));
        item.instances.as_mut().unwrap()[6] = -0.0;
        assert_eq!(upload(item, &mut gpu), Some(0..20));
        assert_eq!(gpu[6].to_bits(), (-0.0f32).to_bits());

        let (_, stream) = list.draw_items.instance_stream_mut(0);
        let batch = stream.as_mut().unwrap();
        batch.range_mut(6..7)[0] = 7.0;
        batch.extend_from_slice(&[8.0; 4]);
        assert_eq!(upload(list.draw_items.render_item_mut(0), &mut gpu), Some(6..24));

        let (_, stream) = list.draw_items.instance_stream_mut(0);
        let batch = stream.as_mut().unwrap();
        batch.truncate(8);
        batch.extend_from_slice(&[5.0; 4]);
        assert_eq!(upload(list.draw_items.render_item_mut(0), &mut gpu), Some(8..12));

        list.clear_draw_items(2);
        let item = list.append_draw_call(2, &sh, &vars);
        item.instances.as_mut().unwrap().extend_from_slice(&[6.0; 12]);
        assert_eq!(upload(item, &mut gpu), Some(0..12));
    }

    #[test]
    fn rebuilt_streams_keep_equal_bytes_and_split_distant_writes() {
        let (sh, vars) = draw_fixture();
        let mut list = CxDrawList::default();
        let mut gpu = Vec::new();
        let mut data = [1.0; 2048];
        data[1] = f32::from_bits(0x7fc00001);
        let item = list.append_draw_call(1, &sh, &vars);
        item.instances.as_mut().unwrap().extend_from_slice(&data);
        assert_eq!(upload(item, &mut gpu), Some(0..2048));
        list.clear_draw_items(2);
        let item = list.append_draw_call(2, &sh, &vars);
        let buffer = item.instances.as_mut().unwrap();
        for row in data.chunks_exact(4) { buffer.extend_from_slice(row); }
        assert_eq!(upload(item, &mut gpu), None);
        list.clear_draw_items(3);
        let item = list.append_draw_call(3, &sh, &vars);
        let buffer = item.instances.as_mut().unwrap();
        data[1] = f32::from_bits(0x7fc00002);
        data[2047] = -0.0;
        for row in data.chunks_exact(4) { buffer.extend_from_slice(row); }
        let (ranges, _) = buffer.uploads.get().for_buffer(data.len(), gpu.len());
        assert_eq!(ranges.collect::<Vec<_>>(), [0..4, 2044..2048]);
        upload(item, &mut gpu);
        assert_eq!(gpu[1].to_bits(), data[1].to_bits());
        assert_eq!(gpu[2047].to_bits(), (-0.0f32).to_bits());
    }

    #[test]
    fn instance_upload_catches_up_each_rotating_buffer_before_reuse() {
        let (sh, vars) = draw_fixture();
        let mut call = CxDrawCall::new(&sh.mapping, &vars);
        let mut data = InstanceBuffer::default();
        data.extend_from_slice(&[0.0; 12]);
        let mut pending = [InstanceChanges::default(); 3];
        let mut slots = [Vec::new(), Vec::new(), Vec::new()];
        let mut submit = |call: &mut CxDrawCall, data: &mut InstanceBuffer, index: usize| {
            let mut written = None;
            call.upload_instances(data, true, |data, changes| {
                written = Some(apply_upload(&mut slots[index], data, changes.for_slot(&mut pending, index)));
            });
            written
        };
        assert_eq!(submit(&mut call, &mut data, 0), Some(0..12));
        for (index, offset, expected) in [(1, 9, 0..12), (2, 1, 0..12), (0, 4, 1..10), (1, 7, 1..8)] {
            data.range_mut(offset..offset + 1)[0] = 1.0;
            call.mark_instances_changed();
            assert_eq!(submit(&mut call, &mut data, index), Some(expected));
        }
        // The stale slot includes pending edits beyond the new end.
        data.truncate(4);
        call.mark_instances_changed();
        assert_eq!(submit(&mut call, &mut data, 2), Some(3..4));
    }

    #[test]
    fn retained_animation_samples_only_dirty_changed_instances() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (mut sh, vars) = draw_fixture();
        let alpha = LiveId(12);
        sh.mapping.instances.push(alpha, ShaderTy::Float, None);
        cx.draw_shaders.shaders.push(sh);
        let list = cx.draw_lists.alloc();
        let id = list.id();
        cx.draw_lists[id].clear_draw_items(7);
        let item = cx.draw_lists[id].append_draw_call(7, &cx.draw_shaders[0], &vars);
        item.instances.as_mut().unwrap().extend([3., 4., 10., 20., 0.5, 4., 4., 10., 20., 0.5]);
        item.kind.draw_call_mut().unwrap().instance_dirty = false;
        let area = Area::Instance(InstanceArea {
            draw_list_id: id, draw_item_id: 0, redraw_id: 7, instance_offset: 0, instance_count: 2,
        });
        let revision = |cx: &Cx| cx.draw_lists[id].draw_items[0].kind.draw_call().unwrap().visual_revision;
        let before = revision(&cx);
        let paint = cx.draw_lists[id].draw_items.paint_revision();
        let epoch = cx.draw_lists.mutation_epoch();
        let mut rect = area.rect(&cx);
        area.set_rect(&mut cx, &rect);
        assert!(area.set_shader_field(&mut cx, alpha, ShaderTy::Float, &[0.5]));
        assert_eq!(revision(&cx), before);
        assert_eq!(cx.draw_lists[id].draw_items.paint_revision(), paint);
        assert_eq!(cx.draw_lists.mutation_epoch(), epoch);
        assert!(!cx.draw_lists[id].draw_items[0].kind.draw_call().unwrap().instance_dirty);
        assert!(area.set_shader_field(&mut cx, alpha, ShaderTy::Float, &[0.25]));
        assert_ne!(revision(&cx), before);
        let values = area.get_read_ref(&cx, alpha, ShaderTy::Float).unwrap();
        assert_eq!((values.buffer[0], values.buffer[values.stride]), (0.25, 0.25));
        rect.pos.x += 5.0;
        area.set_rect(&mut cx, &rect);
        assert_eq!(area.rect(&cx), rect);
        assert!(cx.draw_lists[id].draw_items[0].kind.draw_call().unwrap().instance_dirty);
    }

    #[test]
    fn stale_areas_cannot_read_or_rewrite_a_recycled_lists_paint() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (sh, vars) = draw_fixture();
        cx.draw_shaders.shaders.push(sh);
        let old = cx.draw_lists.alloc();
        let id = old.id();
        let rect = Rect { pos: dvec2(3.0, 4.0), size: dvec2(10.0, 20.0) };
        let paint = |cx: &mut Cx, id: DrawListId| {
            let list = &mut cx.draw_lists[id];
            list.clear_draw_items(7);
            list.rect_areas.push(CxRectArea { rect, draw_clip: (rect.pos, rect.pos + rect.size) });
            let item = list.append_draw_call(7, &cx.draw_shaders[0], &vars);
            item.instances.as_mut().unwrap().extend([3.0, 4.0, 10.0, 20.0]);
        };
        let instance = InstanceArea {
            draw_list_id: id, draw_item_id: 0, redraw_id: 7, instance_offset: 0, instance_count: 1,
        };
        let hit = RectArea { draw_list_id: id, rect_id: 0, redraw_id: 7 };
        paint(&mut cx, id);
        let old_call = Area::Instance(instance);
        assert_eq!(old_call.rect(&cx), rect);
        cx.draw_lists[id].clear_draw_items(8);
        assert!(old_call.get_read_ref(&cx, LiveId(0), ShaderTy::Float).is_none());
        assert_eq!(Area::Rect(hit).clipped_rect(&cx), Rect::default());
        drop(old);
        let replacement = cx.draw_lists.alloc();
        let new_id = replacement.id();
        paint(&mut cx, new_id);
        for stale in [old_call, Area::Rect(hit)] {
            assert!(!stale.is_valid(&cx));
            assert_eq!(stale.rect(&cx), Rect::default());
            assert_eq!(stale.abs_to_rel(&cx, rect.pos), rect.pos);
            stale.set_rect(&mut cx, &Rect::default());
        }
        assert!(old_call.get_read_ref(&cx, LiveId(0), ShaderTy::Float).is_none());
        assert!(old_call.get_write_ref(&mut cx, LiveId(0), ShaderTy::Float, "test").is_none());
        assert_eq!(Area::Instance(InstanceArea { draw_list_id: new_id, ..instance }).rect(&cx), rect);
        assert_eq!(Area::Rect(RectArea { draw_list_id: new_id, ..hit }).clipped_rect(&cx), rect);
    }

    #[test]
    fn recycled_list_does_not_clip_the_next_owners_hit_area() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let shimmer = DrawList::new(&mut cx);
        let old = shimmer.id();
        cx.draw_lists[old].draw_list_has_clip = true;
        cx.draw_lists[old].draw_list_uniforms.view_clip = vec4(5.0, 0.0, 8.0, 20.0);
        drop(shimmer);

        let sheet = DrawList::new(&mut cx);
        let id = sheet.id();
        assert_eq!(old.index(), id.index());
        let rect = Rect { pos: dvec2(20.0, 40.0), size: dvec2(100.0, 30.0) };
        cx.draw_lists[id].rect_areas.push(CxRectArea {
            rect, draw_clip: (rect.pos, rect.pos + rect.size),
        });
        let hit = Area::Rect(RectArea { draw_list_id: id, rect_id: 0, redraw_id: 0 });
        assert_eq!(hit.clipped_rect(&cx), rect);
        assert_eq!(cx.draw_lists[id].draw_list_uniforms.view_clip, CxDrawListUniforms::default().view_clip);
    }

    #[test]
    fn draw_call_uniform_slice_covers_only_its_storage() {
        let uniforms = CxDrawCallUniforms {
            draw_zbias: 0.125,
            pad1: 0.0,
            pad2: 0.0,
            pad3: 0.0,
        };
        assert_eq!(std::mem::size_of_val(uniforms.as_slice()), std::mem::size_of_val(&uniforms));
        assert_eq!(uniforms.as_slice(), &[0.125, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn draw_list_uniform_slice_covers_only_its_storage() {
        let uniforms = CxDrawListUniforms::default();
        assert_eq!(std::mem::size_of_val(uniforms.as_slice()), std::mem::size_of_val(&uniforms));
        assert_eq!(uniforms.as_slice().len(), 24);
        assert_eq!(&uniforms.as_slice()[16..], &[-100000.0, -100000.0, 100000.0, 100000.0, 0.0, 0.0, 0.0, 0.0]);
    }
}
