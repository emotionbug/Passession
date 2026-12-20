//! Conservative paint damage from the *render* tree, independent of pending GPU uploads.
#![cfg_attr(not(any(target_os = "linux", target_os = "android", target_os = "windows", target_os = "macos", target_os = "ios")), allow(dead_code))]
use crate::{
    cx::Cx,
    draw_list::{CxDrawListUniforms, DrawListId, InstanceChanges},
    draw_shader::{CxDrawShaderMapping, DrawShader},
    geometry::{CxGeometry, GeometryId},
    makepad_math::{Mat4, Vec4},
    pass::{PassId, PassUniforms},
    texture::{Texture, TextureId},
    SmallVec,
};
use std::{cell::RefCell, collections::{HashMap, HashSet, VecDeque}};

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn log_oracle(args: std::fmt::Arguments<'_>) {
    #[cfg(target_os = "android")]
    crate::log!("{}", args);
    #[cfg(target_os = "linux")]
    eprintln!("{args}");
}

/// Whether every window frame must repaint in full.
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "android", target_os = "macos", target_os = "ios"))]
pub(crate) fn force_full_redraw() -> bool {
    static FULL_REDRAW: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("PSESS_FULL_REDRAW").is_some_and(|value| value == "1")
    });
    *FULL_REDRAW
}

// A write invalidates readers of the pool slot, even across reuse. The batch
// comparison still checks the full generation of every binding.
#[derive(Clone, Copy, Hash, Eq, PartialEq)]
pub(crate) enum Resource {
    Geometry(usize),
    Texture(usize),
}

impl Resource {
    fn revision(self, cx: &Cx) -> Option<u64> {
        match self {
            Self::Geometry(slot) => Some(cx.geometries.0.pool.get(slot)?.visual_revision),
            Self::Texture(slot) => Some(cx.textures.0.pool.get(slot)?.visual_revision),
        }
    }
}

const RESOURCE_HISTORY: usize = 1024;

struct ResourceWrites {
    revision: u64,
    recent: VecDeque<Resource>,
}

thread_local! {
    static RESOURCE_WRITES: RefCell<ResourceWrites> = const { RefCell::new(ResourceWrites {
        revision: 0, recent: VecDeque::new(),
    }) };
}

// Renderer resources belong to a Cx's UI thread. Each presenter consumes
// its own interval; neither a GPU upload nor a dropped frame retires writes.
pub(crate) fn next_resource_revision(resource: Resource) -> u64 {
    RESOURCE_WRITES.with_borrow_mut(|writes| {
        if writes.recent.len() == RESOURCE_HISTORY { writes.recent.pop_front(); }
        writes.recent.push_back(resource);
        writes.revision += 1;
        writes.revision
    })
}

/// Framebuffer pixels in GL's bottom-left coordinate system, half-open.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DamageRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl DamageRect {
    pub fn full([width, height]: [i32; 2]) -> Self {
        Self { x0: 0, y0: 0, x1: width, y1: height }
    }

    pub fn is_empty(self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    pub fn union(self, other: Self) -> Self {
        if self.is_empty() { return other; }
        if other.is_empty() { return self; }
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    pub fn area(self) -> u64 {
        if self.is_empty() { return 0; }
        u64::from(self.x1.abs_diff(self.x0)) * u64::from(self.y1.abs_diff(self.y0))
    }

    pub fn intersects(self, other: Self) -> bool {
        self.x0.max(other.x0) < self.x1.min(other.x1)
            && self.y0.max(other.y0) < self.y1.min(other.y1)
    }

    /// Origin and size, as EGL damage and Metal scissors take them.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios", target_os = "android", test))]
    pub fn egl(self) -> [i32; 4] {
        [self.x0, self.y0, self.x1 - self.x0, self.y1 - self.y0]
    }
}

/// Keep two distant clusters (e.g. header and composer) without an unbounded
/// list of scissors or a replay per glyph. Never submit overlapping repairs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DamageRegion([DamageRect; 2]);

impl DamageRegion {
    pub fn single(rect: DamageRect) -> Self {
        Self([rect, DamageRect::default()])
    }

    pub fn full(size: [i32; 2]) -> Self {
        Self::single(DamageRect::full(size))
    }

    pub fn rects(&self) -> &[DamageRect] {
        if self.0[0].is_empty() { &[] } else if self.0[1].is_empty() { &self.0[..1] } else { &self.0 }
    }

    pub fn bounds(self) -> DamageRect { self.0[0].union(self.0[1]) }

    pub fn area(self) -> u64 { self.0[0].area() + self.0[1].area() }

    fn intersects(self, rect: DamageRect) -> bool {
        self.0[0].intersects(rect) || self.0[1].intersects(rect)
    }

    fn include(&mut self, other: Self) {
        for &rect in other.rects() { self.add(rect); }
    }

    fn add(&mut self, rect: DamageRect) {
        if rect.is_empty() { return; }
        let [a, b] = self.0;
        if a.is_empty() {
            self.0[0] = rect;
            return;
        }
        let left = a.union(rect);
        if left == a { return; }
        if a.intersects(rect) {
            self.0[0] = left;
            if left.intersects(b) { *self = Self::single(left.union(b)); }
            return;
        }
        if b.is_empty() {
            self.0[1] = rect;
            return;
        }
        let right = b.union(rect);
        if right == b { return; }
        if b.intersects(rect) {
            self.0[1] = right;
            if right.intersects(a) { *self = Self::single(right.union(a)); }
            return;
        }
        // A cheap-looking pair that crosses the third island would force all
        // three into one box. Only compare disjoint pairs.
        let pair = a.union(b);
        let cost = |x: DamageRect, y: DamageRect| {
            if x.intersects(y) { u64::MAX } else { x.area() + y.area() }
        };
        let (l, r, together) = (cost(left, b), cost(a, right), cost(pair, rect));
        self.0 = if together < l.min(r) { [pair, rect] }
            else if l == u64::MAX && r == u64::MAX { [pair.union(rect), DamageRect::default()] }
            else if l <= r { [left, b] } else { [a, right] };
    }

    // Buffer age can split the repair even when the current presentation
    // changes just one strip. Keep each plan local to its own changed pixels.
    #[cfg(any(target_os = "android", test))]
    pub(crate) fn group_scrolling(cx: &Cx, pass: PassId, size: [i32; 2], areas: &[crate::Area],
        logical: &mut Self, repair: &mut Self,
    ) {
        let uniforms = &cx.passes[pass].pass_uniforms;
        for area in areas {
            if logical.0[1].is_empty() && repair.0[1].is_empty() { break; }
            let Some(list) = area.draw_list_id().and_then(|id| cx.draw_lists.checked_index(id)) else { continue };
            if list.pass_id != Some(pass) { continue; }
            let view = area.clipped_rect(cx);
            if view.size.x <= 0.0 || view.size.y <= 0.0 { continue; }
            let Some(project) = rect_projector(&list.draw_list_uniforms.view_transform, uniforms, DamageRect::full(size)) else { continue };
            let end = view.pos + view.size;
            let Some(viewport) = project(view.pos.x as f32, view.pos.y as f32, end.x as f32, end.y as f32) else { continue };
            for region in [&mut *logical, &mut *repair] {
                let [a, b] = region.0;
                if a.intersects(viewport) && b.intersects(viewport) {
                    *region = Self::single(a.union(b));
                }
            }
        }
    }

    fn compact(self) -> Self {
        if self.0[1].is_empty() { return self; }
        // A second traversal must save at least a 128x128 patch and a
        // quarter of the bounding box. Small, nearby updates replay once.
        let bounds = self.bounds();
        let area = bounds.area();
        if area - self.area() < (area / 4).max(128 * 128) {
            Self::single(bounds)
        } else {
            self
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn egl(self) -> [[i32; 4]; 2] { self.0.map(DamageRect::egl) }
}

/// The changes between successfully presented frames, not the repairs used to
/// bring individual buffers up to date. Age one means the immediately previous
/// presentation. Zero/negative age or missing history requires a full repair.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios", target_os = "android", test))]
#[derive(Clone, Default)]
pub(crate) struct DamageHistory {
    frames: [DamageRegion; 4],
    next: usize,
    len: usize,
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios", target_os = "android", test))]
impl DamageHistory {
    pub fn repair(&self, age: i32, current: DamageRegion) -> Option<DamageRegion> {
        let count = usize::try_from(age.checked_sub(1)?).ok()?;
        if count > self.len {
            return None;
        }
        if count == 0 { return Some(current); }
        let len = self.frames.len();
        let mut repair = current;
        for index in 1..=count {
            repair.include(self.frames[(self.next + len - index) % len]);
        }
        Some(repair.compact())
    }

    pub fn push(&mut self, rect: DamageRegion) {
        self.frames[self.next] = rect;
        self.next = (self.next + 1) % self.frames.len();
        self.len = (self.len + 1).min(self.frames.len());
    }

    pub fn invalidate(&mut self) {
        self.len = 0;
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    fn span(x0: i32, x1: i32) -> DamageRegion {
        DamageRegion::single(DamageRect { x0, y0: 0, x1, y1: 1 })
    }

    fn rect(x: i32) -> DamageRegion { span(x, x + 1) }

    #[test]
    fn distant_changes_do_not_repaint_the_middle_or_lose_previous_presentations() {
        let corner = |x, y| DamageRect { x0: x, y0: y, x1: x + 16, y1: y + 16 };
        let mut history = DamageHistory::default();
        history.push(DamageRegion::single(corner(0, 0)));
        let current = DamageRegion::single(corner(900, 900));
        let mut repair = history.repair(2, current).unwrap();
        assert_eq!(repair.area(), 2 * 16 * 16);
        assert!(!repair.rects().iter().any(|r| r.intersects(corner(450, 450))));
        repair.add(corner(4, 4));
        assert_eq!(repair.area(), 20 * 20 + 16 * 16);
        // A third island can merge either pair. Every input must remain
        // covered exactly once, even when a subsequent rect bridges both.
        repair.add(corner(80, 50));
        for (x, y) in [(0, 0), (900, 900), (4, 4), (80, 50)] {
            let patch = corner(x, y);
            assert_eq!(repair.rects().iter().filter(|r| r.union(patch) == **r).count(), 1);
        }
        repair.add(DamageRect::full([1024, 1024]));
        assert_eq!(repair, DamageRegion::full([1024, 1024]));
    }

    #[test]
    fn replay_cost_is_applied_after_all_intervening_damage_is_combined() {
        let patch = |x, y| DamageRegion::single(DamageRect { x0: x, y0: y, x1: x + 16, y1: y + 16 });
        let mut history = DamageHistory::default();
        history.push(patch(110, 750));
        history.push(patch(110, 110));
        let repair = history.repair(3, patch(0, 0)).unwrap();
        assert!(!repair.intersects(patch(50, 50).bounds()));
        for island in [patch(0, 0), patch(110, 110), patch(110, 750)] {
            assert!(repair.intersects(island.bounds()));
        }
    }

    #[test]
    fn repairs_include_only_intervening_presentations() {
        let mut history = DamageHistory::default();
        assert_eq!(history.repair(0, rect(9)), None);
        assert_eq!(history.repair(1, rect(9)), Some(rect(9)));
        assert_eq!(history.repair(2, rect(9)), None);
        history.push(rect(1));
        // This computed repair was dropped, not presented.
        assert_eq!(history.repair(2, rect(0)), Some(span(0, 2)));
        // Coalesced input can go straight from the last presented scene to the
        // latest one. The dropped repair never expands the history.
        history.push(span(3, 5));
        assert_eq!(history.repair(1, rect(9)), Some(rect(9)));
        assert_eq!(history.repair(2, rect(9)), Some(span(3, 10)));
        assert_eq!(history.repair(3, rect(9)), Some(span(1, 10)));
    }

    #[test]
    fn lost_history_and_resize_require_full_repair() {
        let mut history = DamageHistory::default();
        for i in 0..8 {
            history.push(rect(i));
        }
        assert_eq!(history.repair(3, rect(9)), Some(span(6, 10)));
        assert_eq!(history.repair(5, rect(9)), Some(span(4, 10)));
        assert_eq!(history.repair(6, rect(9)), None);
        history.invalidate();
        assert_eq!(history.repair(2, rect(9)), None);
        // Resize also resets buffer identities: the first acquired buffer has age 0.
        assert_eq!(history.repair(0, rect(9)), None);
        history.push(rect(10));
        assert_eq!(history.repair(2, rect(11)), Some(span(10, 12)));
    }

    #[test]
    fn collection_explains_full_frames_without_changing_the_repair() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let pass = crate::pass::Pass::new_with_name(&mut cx, "damage test");
        let list = cx.draw_lists.alloc();
        let (pass, list) = (pass.pass_id(), list.id());
        let mut scene = DamageFrame::default();
        let size = [24, 24];
        let clear = [0; 5];

        let (logical, reason) = scene.collect_inner::<true>(&cx, pass, list, size, clear);
        assert_eq!(logical, scene.collect(&cx, pass, list, size, clear));
        assert_eq!(logical, DamageRegion::full(size));
        assert!(matches!(reason, Some(FullDamageReason::NoBaseline)));
        scene.commit();

        let (_, reason) = scene.collect_inner::<true>(&cx, pass, list, size, clear);
        assert!(matches!(reason, Some(FullDamageReason::EmptyDamage)));

        cx.passes[pass].dont_clear = true;
        let (_, reason) = scene.collect_inner::<true>(&cx, pass, list, size, clear);
        assert!(matches!(reason, Some(FullDamageReason::PaintStateChanged)));
        scene.commit();

        let (_, reason) = scene.collect_inner::<true>(&cx, pass, list, size, clear);
        assert!(matches!(reason, Some(FullDamageReason::LoadExistingColor)));
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use crate::{
        draw_list::{CxDrawItem, DrawList},
        draw_shader::{CxDrawShader, DrawShaderTextureInput, DRAW_SHADER_INPUT_PACKING},
        draw_vars::DrawVars,
        geometry::Geometry,
        makepad_math::dvec2,
        pass::Pass,
        DrawShaderPtr, LiveFileId, LiveId, LivePtr, ShaderTy,
    };

    const SIZE: [i32; 2] = [1024; 2];

    #[test]
    fn only_a_proven_unchanged_draw_can_skip_presentation() {
        use crate::{live_traits::LiveNew, window::WindowHandle};
        let mut s = Scene::new();
        let window = WindowHandle::new(&mut s.cx);
        window.set_pass(&mut s.cx, &s.pass);
        let id = s.pass.pass_id();
        let root = s.root.id();
        s.append(root, &[10.0]);
        s.cx.passes.mark_drawn(id);
        assert_eq!(s.collect(), DamageRegion::full(SIZE));
        s.frame.commit();
        s.cx.passes.clear_dirty(id);

        // Rebuilt but identical. Advance the retained scene, not swap history.
        s.cx.draw_lists[root].clear_draw_items(2);
        s.append(root, &[10.0]);
        s.cx.passes.mark_drawn(id);
        s.cx.passes.clear_dirty(id);
        assert!(s.collect().bounds().is_empty());
        s.frame.commit();
        s.stream(500.0);
        s.cx.passes.mark_drawn(id);
        let delta = s.collect();
        assert!(delta.intersects(strip(510)) && !delta.intersects(strip(20)));
        s.frame.commit();

        // A native exposure overrides a widget redraw, in either order.
        s.cx.repaint_pass(id);
        assert_eq!(s.collect(), DamageRegion::full(SIZE));
        s.frame.commit();
        s.cx.passes.clear_dirty(id);
        s.cx.repaint_pass(id);
        s.cx.passes.mark_drawn(id);
        assert_eq!(s.collect(), DamageRegion::full(SIZE));
        s.frame.commit();
        s.cx.passes.clear_dirty(id);
        s.cx.passes.mark_drawn(id);
        s.cx.redraw_all();
        assert_eq!(s.collect(), DamageRegion::full(SIZE));
    }

    #[test]
    fn offscreen_repairs_require_an_unmodified_committed_attachment() {
        use crate::{pass::PassClearColor, texture::{TextureFormat, TextureSize}};
        let mut s = Scene::new();
        let id = s.pass.pass_id();
        s.cx.passes[id].main_draw_list_id = Some(s.root.id());
        let target = s.cx.textures.alloc(TextureFormat::RenderBGRAu8 { size: TextureSize::Auto, initial: true });
        let tid = target.texture_id();
        s.pass.set_color_texture(&mut s.cx, &target, PassClearColor::ClearWith(Vec4::default()));
        s.append(s.root.id(), &[20.0]);
        let paint = |s: &mut Scene| {
            let plan = s.cx.begin_texture_repair(id, SIZE, true).unwrap();
            let rect = plan.partial().map(|(_, r)| r);
            let texture = &mut s.cx.textures[tid];
            texture.alloc_render(SIZE[0] as usize, SIZE[1] as usize);
            texture.take_initial();
            texture.mark_content_changed();
            plan.finish(&mut s.cx, id);
            rect
        };
        assert_eq!(paint(&mut s), None);
        s.cx.passes.clear_dirty(id);
        s.cx.passes.mark_drawn(id);
        let revision = s.cx.textures[tid].visual_revision;
        assert!(s.cx.begin_texture_repair(id, SIZE, true).is_none());
        assert_eq!(s.cx.textures[tid].visual_revision, revision);
        s.stream(500.0);
        let patch = paint(&mut s).unwrap();
        assert!(patch.intersects(strip(510)) && !patch.intersects(strip(25)));
        s.stream(300.0);
        s.cx.textures[tid].mark_content_changed();
        assert_eq!(paint(&mut s), None);
        s.stream(100.0);
        s.cx.textures[tid].alloc = None;
        assert_eq!(paint(&mut s), None);
        s.stream(700.0);
        assert!(s.cx.begin_texture_repair(id, SIZE, true).unwrap().partial().is_some());
        // Abandoned candidate: no submit, so no usable baseline.
        assert_eq!(paint(&mut s), None);
        s.stream(800.0);
        s.pass.set_color_texture(&mut s.cx, &target, PassClearColor::InitWith(Vec4::default()));
        assert_eq!(paint(&mut s), None);
        assert!(s.cx.passes[id].texture_history.is_none());
    }

    fn strip(x: i32) -> DamageRect {
        DamageRect { x0: x, x1: x + 1, y0: 0, y1: SIZE[1] }
    }

    struct Scene {
        cx: Cx,
        pass: Pass,
        root: DrawList,
        geometry: Geometry,
        frame: DamageFrame,
    }

    impl Scene {
        fn new() -> Self {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let pass = Pass::new_with_name(&mut cx, "batch");
            cx.passes[pass.pass_id()].set_ortho_matrix(dvec2(0.0, 0.0), dvec2(1024.0, 1024.0));
            let root = DrawList::new(&mut cx);
            let geometry = Geometry::new(&mut cx);
            geometry.update(&mut cx, vec![0, 1, 2], vec![0.0, 0.0, 1.0, 0.0, 1.0, 1.0]);
            let mut mapping = CxDrawShaderMapping::from_draw_shader_def(
                &Default::default(), Default::default(), DRAW_SHADER_INPUT_PACKING,
            );
            mapping.fragments_bounded_by_clip = true;
            mapping.geometries.total_slots = 2;
            mapping.instances.total_slots = 9;
            mapping.rect_pos = Some(0);
            mapping.rect_size = Some(2);
            mapping.draw_clip = Some(4);
            mapping.user_uniforms.total_slots = 1;
            mapping.textures.push(DrawShaderTextureInput { id: LiveId(1), ty: ShaderTy::Texture2D });
            cx.draw_shaders.shaders.push(CxDrawShader {
                class_prop: LiveId(0), type_name: LiveId(0), os_shader_id: Some(0), mapping,
            });
            Self { cx, pass, root, geometry, frame: DamageFrame::default() }
        }

        fn append(&mut self, list: DrawListId, xs: &[f32]) -> &mut CxDrawItem {
            let vars = DrawVars {
                geometry_id: Some(self.geometry.geometry_id()),
                draw_shader: Some(DrawShader {
                    draw_shader_generation: 0, draw_shader_id: 0,
                    draw_shader_ptr: DrawShaderPtr(LivePtr::from_index(LiveFileId(0), 0, Default::default())),
                }),
                ..Default::default()
            };
            let item = self.cx.draw_lists[list].append_draw_call(1, &self.cx.draw_shaders[0], &vars);
            for &x in xs {
                item.instances.as_mut().unwrap().extend_from_slice(&[
                    x, 100.0, 32.0, 64.0, 0.0, 0.0, 1024.0, 1024.0, 1.0,
                ]);
            }
            item
        }

        fn stream(&mut self, x: f32) {
            let items = &mut self.cx.draw_lists[self.root.id()].draw_items;
            let (_, buffer) = items.instance_stream_mut(0);
            let mut batch = buffer.take().unwrap();
            let start = batch.len();
            batch.extend_from_slice(&[x, 100.0, 32.0, 64.0, 0.0, 0.0, 0.0, 0.0, 1.0]);
            batch.range_mut(start + 6..start + 8).fill(1024.0);
            *buffer = Some(batch);
        }

        fn retained_leaves(&mut self) -> Vec<DrawList> {
            (0..32).map(|_| {
                let leaf = DrawList::new(&mut self.cx);
                self.cx.draw_lists[self.root.id()].append_sub_list(1, leaf.id());
                leaf
            }).collect()
        }

        fn collect(&mut self) -> DamageRegion {
            self.frame.collect(&self.cx, self.pass.pass_id(), self.root.id(), SIZE, [0; 5])
        }

        fn compare_walk(&mut self) -> DamageRegion {
            // Same presentation baseline, but force the reference through every
            // draw call. Compare replay state as well as the logical repair.
            let mut reference = self.frame.clone();
            reference.subtrees.clear();
            let expected = reference.collect(&self.cx, self.pass.pass_id(), self.root.id(), SIZE, [0; 5]);
            let damage = self.collect();
            assert_eq!(damage, expected);
            assert_eq!(self.frame.pending_len, reference.visited_calls);
            for ordinal in 0..reference.visited_calls {
                let item = &self.frame.items[ordinal];
                let other = &reference.items[ordinal];
                assert_eq!(item.bounds, other.bounds, "ordinal {ordinal}");
                assert!(item.state == other.state, "paint or depth mismatch at {ordinal}");
            }
            damage
        }
    }

    #[test]
    fn rebuilt_batch_tracks_only_changed_instances_since_the_last_present() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        scene.append(root, &[500.0]);
        scene.append(root, &[10.0, 500.0, 950.0]);
        scene.collect();
        scene.frame.commit();

        let items = &mut scene.cx.draw_lists[root].draw_items;
        items[0].redraw_id += 1;
        items[1].redraw_id += 1;
        let data = items[1].instances.as_mut().unwrap();
        data[8] = 0.0;
        data[18] = 880.0;
        let damage = scene.collect();
        assert!(damage.intersects(strip(20)) && damage.intersects(strip(960)));
        assert!(damage.intersects(strip(890)) && !damage.intersects(strip(510)));

        // Dropping this candidate must not move either the snapshot or the old bounds.
        let item = &mut scene.cx.draw_lists[root].draw_items[1];
        item.instances.as_mut().unwrap().truncate(18);
        item.kind.draw_call_mut().unwrap().mark_instances_changed();
        let damage = scene.collect();
        assert!(damage.intersects(strip(20)) && damage.intersects(strip(960)));
        assert!(!damage.intersects(strip(510)) && !damage.intersects(strip(890)));
        scene.frame.commit();
        assert_eq!(scene.collect(), DamageRegion::full(SIZE));
    }

    #[test]
    fn appended_instances_extend_coverage_without_repairing_the_prefix() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        scene.append(root, &[10.0]);
        scene.collect();
        scene.frame.commit();
        let item = &mut scene.cx.draw_lists[root].draw_items[0];
        let data = item.instances.as_mut().unwrap();
        let mut appended: [f32; 9] = data.as_slice().try_into().unwrap();
        appended[0] = 950.0;
        data.extend_from_slice(&appended);
        item.kind.draw_call_mut().unwrap().mark_instances_changed();
        let damage = scene.collect();
        assert!(!damage.intersects(strip(20)) && damage.intersects(strip(960)));
        assert!(!scene.frame.should_cull(0, strip(20)));
        assert!(scene.frame.should_cull(0, strip(500)));
        scene.frame.commit();

        // A later rebuild can both append and change the existing prefix.
        let item = &mut scene.cx.draw_lists[root].draw_items[0];
        let data = item.instances.as_mut().unwrap();
        data.extend_from_slice(&appended);
        data[8] = 0.5;
        item.kind.draw_call_mut().unwrap().mark_instances_changed();
        let damage = scene.collect();
        assert!(damage.intersects(strip(20)) && damage.intersects(strip(960)));
        assert!(!damage.intersects(strip(500)));
    }

    #[test]
    fn streamed_and_rebuilt_repairs_match_across_skipped_and_delayed_presents() {
        let mut stream = Scene::new();
        let mut rebuild = Scene::new();
        let mut xs = vec![10.0; 128];
        for scene in [&mut stream, &mut rebuild] {
            scene.append(scene.root.id(), &xs);
            scene.collect();
            scene.frame.commit();
        }
        let root = rebuild.root.id();
        for (x, present, staged) in [(940.0, false, 1), (944.0, true, 2), (948.0, true, 1)] {
            stream.stream(x);
            xs.push(x);
            rebuild.cx.draw_lists[root].clear_draw_items(1);
            rebuild.append(root, &xs);
            let damage = stream.collect();
            assert_eq!(damage, rebuild.collect());
            assert!(damage.intersects(strip(960)) && !damage.intersects(strip(20)));
            for scene in [&mut stream, &mut rebuild] {
                assert!(!scene.frame.should_cull(0, strip(20)));
                assert!(scene.frame.should_cull(0, strip(500)));
                assert!(!scene.frame.should_cull(0, strip(960)));
                assert_eq!(scene.frame.updates[0].next.values.len(), staged * 9);
                if present { scene.frame.commit(); }
            }
        }

        // The producer can advance before an asynchronous present completes.
        stream.stream(500.0);
        stream.collect();
        let item = &mut stream.cx.draw_lists[stream.root.id()].draw_items[0];
        item.instances.as_mut().unwrap().range_mut(xs.len() * 9..xs.len() * 9 + 1)[0] = 950.0;
        item.kind.draw_call_mut().unwrap().mark_instances_changed();
        stream.frame.commit();
        let damage = stream.collect();
        assert!(damage.intersects(strip(510)) && damage.intersects(strip(960)));
        assert!(!damage.intersects(strip(20)));
    }

    #[test]
    fn tail_edits_repair_the_prefix_when_required_and_truncation_drops_old_coverage() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        scene.append(root, &[10.0; 64]);
        scene.collect();
        scene.frame.commit();

        let item = &mut scene.cx.draw_lists[root].draw_items[0];
        item.instances.as_mut().unwrap().range_mut(61 * 9..62 * 9)[4] = -0.0;
        scene.stream(950.0);
        let damage = scene.collect();
        assert!(damage.intersects(strip(20)) && damage.intersects(strip(960)));
        assert!(!damage.intersects(strip(500)));
        scene.frame.commit();

        let call = scene.cx.draw_lists[root].draw_items[0].kind.draw_call_mut().unwrap();
        call.user_uniforms[0] = 1.0;
        call.mark_uniforms_changed();
        scene.stream(952.0);
        let damage = scene.collect();
        assert!(damage.intersects(strip(20)) && damage.intersects(strip(960)));
        scene.frame.commit();

        let (_, buffer) = scene.cx.draw_lists[root].draw_items.instance_stream_mut(0);
        buffer.as_mut().unwrap().truncate(64 * 9);
        let damage = scene.collect();
        assert!(damage.intersects(strip(960)) && !damage.intersects(strip(20)));
        assert!(scene.frame.should_cull(0, strip(960)));
        scene.frame.commit();
        scene.stream(500.0);
        let damage = scene.collect();
        assert!(damage.intersects(strip(510)) && !damage.intersects(strip(960)));
        assert!(!damage.intersects(strip(20)));
    }

    #[test]
    fn sparse_edits_project_only_touched_blocks_and_cull_using_the_candidate() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        let mut xs = vec![500.0; 10_000];
        xs[0] = 10.0;
        xs[9999] = 950.0;
        scene.append(root, &xs);
        scene.collect();
        scene.frame.commit();
        let edit = |s: &mut Scene, index: usize, value| {
            let (_, buffer) = s.cx.draw_lists[root].draw_items.instance_stream_mut(0);
            buffer.as_mut().unwrap().update_field(index * 9, 9, 1, &[value]);
        };
        edit(&mut scene, 0, 12.0);
        let patch = scene.collect();
        assert_eq!(scene.frame.projected, BLOCK_INSTANCES + 1);
        assert_eq!(scene.frame.updates[0].next.values, [12.0]);
        assert!(patch.intersects(strip(11)) && !patch.intersects(strip(510)));
        let range = |s: &Scene, x| {
            let mut cursor = DamageCursor::new((&s.frame, strip(x)));
            if cursor.cull_next() { return 0..0; }
            cursor.instance_range(xs.len())
        };
        assert_eq!(range(&scene, 20), 0..64);
        assert_eq!(range(&scene, 960), 9984..10000);
        // Replace a staged paint, then commit it after the producer advances.
        edit(&mut scene, 9999, 500.0);
        let repair = scene.collect();
        assert!(repair.intersects(strip(11)) && repair.intersects(strip(960)));
        assert_eq!(range(&scene, 960), 0..0);
        edit(&mut scene, 75, 950.0);
        scene.frame.commit();
        assert!(scene.collect().intersects(strip(960)));
        assert_eq!(range(&scene, 960), 64..128);
        scene.frame.commit();
        let (_, data) = scene.cx.draw_lists[root].draw_items.instance_stream_mut(0);
        data.as_mut().unwrap().truncate(64 * 9);
        assert!(scene.collect().intersects(strip(960)));
        assert!(scene.frame.should_cull(0, strip(960)));
        scene.frame.commit();
        scene.stream(950.0);
        assert!(scene.collect().intersects(strip(960)));
        assert_eq!(scene.frame.projected, 1);
    }

    #[test]
    fn scrolling_groups_visible_strips_without_joining_the_header_or_damaging_idle_pixels() {
        use crate::{Area, CxRectArea, Rect, RectArea};
        let mut scene = Scene::new();
        let id = scene.root.id();
        let pass = scene.pass.pass_id();
        let list = &mut scene.cx.draw_lists[id];
        list.pass_id = Some(pass);
        list.draw_list_uniforms.view_transform.v[13] = 128.0;
        list.rect_areas.push(CxRectArea {
            rect: Rect { pos: dvec2(0.0, 0.0), size: dvec2(512.0, 1024.0) },
            draw_clip: (dvec2(0.0, 256.0), dvec2(512.0, 768.0)),
        });
        let area = Area::Rect(RectArea { draw_list_id: id, rect_id: 0, redraw_id: list.redraw_id });
        let group = |logical: &mut DamageRegion, repair: &mut DamageRegion| {
            DamageRegion::group_scrolling(&scene.cx, pass, SIZE, &[area], logical, repair);
        };
        // Screen y=384..896 after clipping and translation, GL y=128..640.
        let line = |y| DamageRect { x0: 16, x1: 480, y0: y, y1: y + 20 };
        let (top, bottom, header) = (line(600), line(150), line(900));
        let mut history = DamageHistory::default();
        history.push(DamageRegion::single(bottom));
        let mut logical = DamageRegion::single(top);
        let mut repair = history.repair(2, logical).unwrap();
        assert_eq!(repair.rects().len(), 2);
        group(&mut logical, &mut repair);
        assert_eq!(logical.rects(), &[top]);
        assert_eq!(repair.rects(), &[top.union(bottom)]);

        let mut logical = DamageRegion([top, bottom]);
        let mut repair = logical;
        group(&mut logical, &mut repair);
        assert_eq!(logical.rects(), &[top.union(bottom)]);
        assert_eq!(repair, logical);
        history.push(logical);
        let mut logical = DamageRegion::single(header);
        let mut repair = history.repair(2, logical).unwrap();
        group(&mut logical, &mut repair);
        assert_eq!(repair.rects(), &[header, top.union(bottom)]);
        assert_eq!(logical.rects(), &[header]);
        let mut idle = DamageRegion::default();
        group(&mut idle, &mut repair);
        assert!(idle.rects().is_empty());
    }

    #[test]
    fn split_repairs_account_for_the_extra_submissions() {
        let mut scene = Scene::new();
        for _ in 0..256 { scene.append(scene.root.id(), &[10.0, 950.0]); }
        scene.collect();
        let mut region = DamageRegion::default();
        for x in [10, 950] {
            region.add(DamageRect { x0: x, x1: x + 16, y0: 865, y1: 885 });
        }
        let merged = scene.frame.replay_region(region.compact());
        assert_eq!(merged.rects(), &[region.bounds()]);
        assert_eq!(scene.frame.replay_region(DamageRegion([strip(20), strip(960)])).rects().len(), 2);
    }

    #[test]
    fn invalid_tails_and_external_pixels_veto_partial_replay() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        scene.append(root, &[10.0]);
        scene.collect();
        scene.frame.commit();
        scene.stream(f32::NAN);
        assert_eq!(scene.collect(), DamageRegion::full(SIZE));
        assert!(!scene.frame.should_cull(0, strip(500)));
        scene.frame.commit();

        let item = &mut scene.cx.draw_lists[root].draw_items[0];
        item.instances.as_mut().unwrap()[9] = 950.0;
        item.kind.draw_call_mut().unwrap().mark_instances_changed();
        assert_eq!(scene.collect(), DamageRegion::full(SIZE));
        scene.frame.commit();

        let external = scene.cx.textures.alloc(crate::texture::TextureFormat::DepthD32 {
            size: crate::texture::TextureSize::Auto, initial: false,
        });
        let call = scene.cx.draw_lists[root].draw_items[0].kind.draw_call_mut().unwrap();
        call.texture_slots[0] = Some(external);
        for x in [950.0, 952.0] {
            scene.stream(x);
            assert_eq!(scene.collect(), DamageRegion::full(SIZE));
            scene.frame.commit();
        }
        let call = scene.cx.draw_lists[root].draw_items[0].kind.draw_call_mut().unwrap();
        call.texture_slots[0] = None;
        scene.collect();
        scene.frame.commit();
        scene.stream(500.0);
        assert!(!scene.collect().intersects(strip(20)));
        scene.frame.invalidate();
        assert_eq!(scene.collect(), DamageRegion::full(SIZE));
        scene.frame.commit();
        scene.stream(504.0);
        let damage = scene.collect();
        assert!(damage.intersects(strip(510)) && !damage.intersects(strip(20)));
    }

    #[test]
    fn emptying_one_batch_erases_its_pixels_alongside_another_edit() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        scene.append(root, &[10.0]);
        scene.append(root, &[950.0]);
        scene.collect();
        scene.frame.commit();
        let items = &mut scene.cx.draw_lists[root].draw_items;
        items[0].instances.as_mut().unwrap().clear();
        items[0].kind.draw_call_mut().unwrap().mark_instances_changed();
        items[1].instances.as_mut().unwrap()[8] = 0.5;
        items[1].kind.draw_call_mut().unwrap().mark_instances_changed();
        let damage = scene.collect();
        assert!(damage.intersects(strip(20)) && damage.intersects(strip(960)));
        assert!(!damage.intersects(strip(500)));
        assert!(scene.frame.should_cull(0, strip(20)));
    }

    #[test]
    fn material_and_resource_changes_repair_both_islands_and_cull_the_gap() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        let a = scene.cx.textures.alloc(Default::default());
        let b = scene.cx.textures.alloc(Default::default());
        // A later geometry stamp masks both texture stamps in the batch maximum.
        scene.geometry.update(&mut scene.cx, vec![0, 1, 2], vec![0.0, 0.0, 1.0, 0.0, 1.0, 1.0]);
        let item = scene.append(root, &[10.0, 950.0]);
        item.kind.draw_call_mut().unwrap().texture_slots[0] = Some(a.clone());
        scene.collect();
        scene.frame.commit();

        let call = scene.cx.draw_lists[root].draw_items[0].kind.draw_call_mut().unwrap();
        call.texture_slots[0] = Some(b.clone());
        let damage = scene.collect();
        assert!(a.is_unique());
        assert!(damage.intersects(strip(20)) && damage.intersects(strip(960)));
        assert!(!damage.intersects(strip(500)));
        assert!(scene.frame.should_cull(0, strip(500)));
        assert!(!scene.frame.should_cull(0, strip(960)));
        scene.frame.commit();

        scene.cx.textures[b.texture_id()].mark_content_changed();
        assert_eq!(scene.collect(), damage);
        scene.frame.commit();
        let call = scene.cx.draw_lists[root].draw_items[0].kind.draw_call_mut().unwrap();
        call.user_uniforms[0] = -0.0;
        call.mark_uniforms_changed();
        assert_eq!(scene.collect(), damage);
        scene.frame.commit();

        // Vertices outside the unit square can reach the entire draw clip.
        scene.geometry.update(&mut scene.cx, vec![0, 1, 2], vec![-1.0, 0.0, 1.0, 0.0, 1.0, 1.0]);
        assert_eq!(scene.collect(), DamageRegion::full(SIZE));
    }

    #[test]
    fn late_atlas_damage_tracks_sampler_and_slot_since_presentation_not_upload() {
        use crate::{draw_shader::GlyphSampling, texture::{TextureFormat, TextureUpdated},
            makepad_math::{PointUsize, RectUsize, SizeUsize}};
        let mut scene = Scene::new();
        let mapping = &mut scene.cx.draw_shaders.shaders[0].mapping;
        mapping.glyph_sampling = Some(GlyphSampling { sampler: 8, min: 9, max: 11, atlas_sizes: [0, 2] });
        mapping.instances.total_slots = 13;
        mapping.user_uniforms.total_slots = 4;
        mapping.textures.push(DrawShaderTextureInput { id: LiveId(2), ty: ShaderTy::Texture2D });
        let gray = scene.cx.textures.alloc(TextureFormat::VecRu8 {
            width: 16, height: 4, data: Some(vec![0; 64]), unpack_row_length: None, updated: TextureUpdated::Empty,
        });
        let color = scene.cx.textures.alloc(TextureFormat::VecBGRAu8_32 {
            width: 16, height: 4, data: Some(vec![0; 64]), updated: TextureUpdated::Empty,
        });
        let root = scene.root.id();
        for glyphs in [&[(10.0, 0.0, 0.0), (500.0, 0.0, 0.25), (600.0, 1.0, 0.0)][..],
            &[(950.0, 0.0, 0.5)][..]]
        {
            let item = scene.append(root, &[]);
            let call = item.kind.draw_call_mut().unwrap();
            call.texture_slots[0] = Some(gray.clone());
            call.texture_slots[1] = Some(color.clone());
            call.user_uniforms[..4].copy_from_slice(&[16.0, 4.0, 16.0, 4.0]);
            for &(x, sampler, u) in glyphs {
                item.instances.as_mut().unwrap().extend_from_slice(&[
                    x, 100.0, 32.0, 64.0, 0.0, 0.0, 1024.0, 1024.0, sampler, u, 0.0, u + 0.25, 1.0,
                ]);
            }
        }
        let _leaves = scene.retained_leaves();
        scene.collect();
        scene.frame.commit();
        let first = RectUsize::new(PointUsize::new(0, 0), SizeUsize::new(4, 4));
        gray.atlas_u8_mut(&mut scene.cx)[0] = 255;
        gray.put_atlas_u8(&mut scene.cx, Vec::new(), TextureUpdated::Full, &[first]);
        scene.cx.textures[gray.texture_id()].clear_updated();
        let repair = scene.collect();
        assert!(repair.intersects(strip(20)));
        assert!(!repair.intersects(strip(510)) && !repair.intersects(strip(610)) && !repair.intersects(strip(960)));
        assert_eq!(scene.frame.projected, 1);
        assert_eq!(scene.frame.visited_headers, 1);

        // Replace (don't commit) the candidate. Another pass consuming the
        // GPU upload cannot acknowledge the first patch for this presenter.
        color.atlas_u32_mut(&mut scene.cx)[0] = u32::MAX;
        color.put_atlas_u32(&mut scene.cx, Vec::new(), TextureUpdated::Full, &[first]);
        let repair = scene.collect();
        assert!(repair.intersects(strip(20)) && repair.intersects(strip(610)));
        assert!(!repair.intersects(strip(510)) && !repair.intersects(strip(960)));
        scene.frame.commit();

        // A simultaneous instance edit still erases both its old and new
        // locations. The patch must not replace that independent delta.
        let item = &mut scene.cx.draw_lists[root].draw_items[0];
        item.instances.as_mut().unwrap()[2 * 13] = 700.0;
        item.kind.draw_call_mut().unwrap().mark_instances_changed();
        gray.atlas_u8_mut(&mut scene.cx)[0] = 127;
        gray.put_atlas_u8(&mut scene.cx, Vec::new(), TextureUpdated::Full, &[first]);
        let repair = scene.collect();
        assert!(repair.intersects(strip(20)) && repair.intersects(strip(610)) && repair.intersects(strip(710)));
        assert!(!repair.intersects(strip(960)));
        scene.frame.commit();

        for value in 0..=crate::texture::AtlasPatches::LIMIT {
            gray.atlas_u8_mut(&mut scene.cx)[0] = value as u8;
            gray.put_atlas_u8(&mut scene.cx, Vec::new(), TextureUpdated::Full, &[first]);
        }
        let repair = scene.collect();
        assert!(repair.intersects(strip(510)) && repair.intersects(strip(960)));
        scene.frame.commit();

        // A generic replacement followed by a known patch is not a
        // patch-only history. The entire bound material must be repaired.
        let pixels = gray.take_vec_u8(&mut scene.cx);
        gray.put_back_vec_u8(&mut scene.cx, pixels, None);
        gray.put_atlas_u8(&mut scene.cx, Vec::new(), TextureUpdated::Full, &[first]);
        let repair = scene.collect();
        assert!(repair.intersects(strip(510)) && repair.intersects(strip(960)));
        scene.frame.commit();

        // An overridden shader can read anywhere on the page.
        scene.cx.draw_shaders.shaders[0].mapping.glyph_sampling = None;
        gray.put_atlas_u8(&mut scene.cx, Vec::new(), TextureUpdated::Full, &[first]);
        let repair = scene.collect();
        assert!(repair.intersects(strip(510)) && repair.intersects(strip(960)));
    }

    #[test]
    fn compiling_an_earlier_slot_invalidates_later_depth_even_with_identical_inputs() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        let mapping = scene.cx.draw_shaders[0].mapping.clone();
        scene.cx.draw_shaders.shaders.push(CxDrawShader {
            class_prop: LiveId(0), type_name: LiveId(0), os_shader_id: None, mapping,
        });
        let item = scene.append(root, &[10.0]);
        item.kind.draw_call_mut().unwrap().draw_shader.draw_shader_id = 1;
        scene.append(root, &[950.0]);
        scene.collect();
        scene.frame.commit();
        scene.cx.draw_shaders[1].os_shader_id = Some(1);
        let damage = scene.collect();
        assert!(damage.intersects(strip(20)) && damage.intersects(strip(960)));
        assert!(!damage.intersects(strip(500)));
    }

    #[test]
    fn retained_collection_skips_nested_batches_across_unrelated_resource_writes() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        let branch = DrawList::new(&mut scene.cx);
        let leaf = DrawList::new(&mut scene.cx);
        scene.cx.draw_lists[root].append_sub_list(1, branch.id());
        scene.cx.draw_lists[branch.id()].append_sub_list(1, leaf.id());
        let atlas = scene.cx.textures.alloc(Default::default());
        for _ in 0..64 {
            let item = scene.append(leaf.id(), &[10.0, 950.0]);
            item.kind.draw_call_mut().unwrap().texture_slots[0] = Some(atlas.clone());
        }
        scene.append(root, &[500.0]);
        scene.collect();
        scene.frame.commit();

        let unrelated = scene.cx.textures.alloc(Default::default());
        scene.cx.textures[unrelated.texture_id()].mark_content_changed();
        let submitted = scene.cx.draw_lists[leaf.id()].draw_items.render_item_mut(0);
        submitted.kind.draw_call_mut().unwrap().draw_call_uniforms.draw_zbias = 0.125;
        let call = scene.cx.draw_lists[root].draw_items[1].kind.draw_call_mut().unwrap();
        call.user_uniforms[0] = 1.0;
        call.mark_uniforms_changed();
        let damage = scene.compare_walk();
        assert_eq!(scene.frame.visited_calls, 1);
        assert!(damage.intersects(strip(510)) && !damage.intersects(strip(20)));
        let mut ordinal = 0;
        let mut bias = 0.0;
        assert!(scene.frame.skip_list(leaf.id(), damage.bounds(), &mut ordinal, &mut bias));
        assert_eq!(ordinal, 64);
        assert_eq!(bias.to_bits(), scene.frame.items[ordinal].state.batch.zbias);
        scene.frame.commit();

        // Even an unchanged scene keeps the untracked-repaint fallback.
        assert_eq!(scene.compare_walk(), DamageRegion::full(SIZE));
        assert_eq!(scene.frame.visited_calls, 0);
        scene.frame.commit();
        scene.cx.textures[atlas.texture_id()].mark_content_changed();
        let damage = scene.compare_walk();
        assert!(damage.intersects(strip(20)) && damage.intersects(strip(960)));
        assert!(!damage.intersects(strip(510)));
    }

    #[test]
    fn retained_collection_tracks_nested_views_reordering_and_released_children() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        let branch = DrawList::new(&mut scene.cx);
        let a = DrawList::new(&mut scene.cx);
        let b = DrawList::new(&mut scene.cx);
        scene.cx.draw_lists[root].append_sub_list(1, branch.id());
        scene.cx.draw_lists[branch.id()].append_sub_list(1, a.id());
        scene.cx.draw_lists[branch.id()].append_sub_list(1, b.id());
        scene.append(a.id(), &[10.0]);
        scene.append(b.id(), &[950.0]);
        scene.collect();
        scene.frame.commit();

        scene.cx.draw_lists[a.id()].draw_list_uniforms.view_shift.x = 300.0;
        let damage = scene.compare_walk();
        assert!(damage.intersects(strip(20)) && damage.intersects(strip(320)));
        assert!(!damage.intersects(strip(960)));
        assert_eq!(scene.frame.visited_calls, 1);
        scene.frame.commit();

        scene.cx.draw_lists[branch.id()].detach_sub_list(a.id());
        scene.cx.draw_lists[branch.id()].append_sub_list(2, a.id());
        let damage = scene.compare_walk();
        assert!(damage.intersects(strip(320)) && damage.intersects(strip(960)));
        scene.frame.commit();

        drop(a);
        scene.cx.draw_lists.release_unused();
        let damage = scene.compare_walk();
        assert!(damage.intersects(strip(320)) && !damage.intersects(strip(960)));
        assert_eq!(scene.frame.pending_len, 1);
        scene.frame.commit();

        // Reusing the pool slot must not bring the detached generation back.
        let replacement = DrawList::new(&mut scene.cx);
        scene.append(replacement.id(), &[10.0]);
        let item = scene.cx.draw_lists[b.id()].draw_items.edit_item_mut(0);
        item.instances.as_mut().unwrap()[8] = 0.5;
        item.kind.draw_call_mut().unwrap().mark_instances_changed();
        let damage = scene.compare_walk();
        assert!(damage.intersects(strip(960)) && !damage.intersects(strip(20)));
    }

    #[test]
    fn retained_collection_rolls_back_a_dropped_tree_and_commits_only_the_staged_paint() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        let child = DrawList::new(&mut scene.cx);
        scene.cx.draw_lists[root].append_sub_list(1, child.id());
        scene.append(child.id(), &[10.0]);
        scene.collect();
        scene.frame.commit();

        scene.cx.draw_lists[child.id()].draw_list_uniforms.view_transform.v[12] = 200.0;
        scene.append(root, &[950.0]);
        assert!(scene.compare_walk().intersects(strip(220)));
        scene.cx.draw_lists[root].clear_draw_items(2);
        scene.cx.draw_lists[root].append_sub_list(2, child.id());
        scene.cx.draw_lists[child.id()].draw_list_uniforms.view_transform.v[12] = 500.0;
        let damage = scene.compare_walk();
        assert!(damage.intersects(strip(20)) && damage.intersects(strip(520)));
        assert!(!damage.intersects(strip(220)) && !damage.intersects(strip(960)));

        let item = &mut scene.cx.draw_lists[child.id()].draw_items[0];
        item.instances.as_mut().unwrap()[0] = 450.0;
        item.kind.draw_call_mut().unwrap().mark_instances_changed();
        scene.frame.commit();
        let damage = scene.compare_walk();
        assert!(damage.intersects(strip(520)) && damage.intersects(strip(960)));
        assert!(!damage.intersects(strip(20)));
    }

    #[test]
    fn sparse_resource_writes_visit_only_current_readers() {
        let mut scene = Scene::new();
        let leaves = scene.retained_leaves();
        let shared = scene.cx.textures.alloc(Default::default());
        let other = scene.cx.textures.alloc(Default::default());
        let shape = Geometry::new(&mut scene.cx);
        let unused = Geometry::new(&mut scene.cx);
        let update = |geometry: &Geometry, cx: &mut Cx| {
            geometry.update(cx, vec![0, 1, 2], vec![0.0, 0.0, 1.0, 0.0, 1.0, 1.0]);
        };
        update(&shape, &mut scene.cx);
        for (i, leaf) in leaves.iter().enumerate() {
            let x = match i { 3 => 10.0, 17 => 500.0, 27 => 950.0, _ => 250.0 };
            let call = scene.append(leaf.id(), &[x]).kind.draw_call_mut().unwrap();
            match i {
                3 | 27 => call.texture_slots[0] = Some(shared.clone()),
                17 => call.geometry_id = Some(shape.geometry_id()),
                _ => {}
            }
        }
        scene.collect();
        scene.frame.commit();
        scene.cx.passes.clear_dirty(scene.pass.pass_id());
        scene.cx.passes.mark_drawn(scene.pass.pass_id());
        update(&unused, &mut scene.cx);
        scene.cx.textures[other.texture_id()].mark_content_changed();
        assert!(scene.compare_walk().bounds().is_empty());
        assert_eq!((scene.frame.visited_headers, scene.frame.visited_calls), (0, 0));
        scene.frame.commit();

        for _ in 0..3 { scene.cx.textures[shared.texture_id()].mark_content_changed(); }
        let repair = scene.compare_walk();
        assert!(repair.intersects(strip(20)) && repair.intersects(strip(960)));
        assert!(!repair.intersects(strip(510)));
        assert_eq!((scene.frame.visited_headers, scene.frame.visited_calls), (2, 2));
        scene.frame.commit();

        update(&shape, &mut scene.cx);
        let repair = scene.compare_walk();
        assert!(repair.intersects(strip(510)) && !repair.intersects(strip(260)));
        assert_eq!((scene.frame.visited_headers, scene.frame.visited_calls), (1, 1));
        scene.frame.commit();

        let bind = |scene: &mut Scene, i: usize, texture| {
            let item = &mut scene.cx.draw_lists[leaves[i].id()].draw_items[0];
            item.kind.draw_call_mut().unwrap().texture_slots[0] = texture;
        };
        bind(&mut scene, 3, Some(other.clone()));
        assert!(scene.compare_walk().intersects(strip(20)));
        scene.frame.commit();
        scene.cx.textures[shared.texture_id()].mark_content_changed();
        let repair = scene.compare_walk();
        assert!(repair.intersects(strip(960)) && !repair.intersects(strip(20)));
        assert_eq!((scene.frame.visited_headers, scene.frame.visited_calls), (1, 1));
        scene.frame.commit();
        scene.cx.textures[other.texture_id()].mark_content_changed();
        assert!(scene.compare_walk().intersects(strip(20)));
        scene.frame.commit();

        let old = shared.texture_id();
        bind(&mut scene, 27, None);
        drop(shared);
        let recycled = scene.cx.textures.alloc(Default::default());
        assert_eq!(old.0, recycled.texture_id().0);
        assert_ne!(old, recycled.texture_id());
        bind(&mut scene, 27, Some(recycled.clone()));
        assert!(scene.compare_walk().intersects(strip(960)));
        scene.frame.commit();
        scene.cx.textures[recycled.texture_id()].mark_content_changed();
        assert!(scene.compare_walk().intersects(strip(960)));
        assert_eq!(scene.frame.visited_calls, 1);
    }

    #[test]
    fn resource_history_tracks_presented_bindings_across_rollback_and_overflow() {
        let mut scene = Scene::new();
        let leaves = scene.retained_leaves();
        let a = scene.cx.textures.alloc(Default::default());
        let b = scene.cx.textures.alloc(Default::default());
        let leaf = leaves[12].id();
        let item = scene.append(leaf, &[10.0]);
        item.kind.draw_call_mut().unwrap().texture_slots[0] = Some(a.clone());
        scene.append(leaves[31].id(), &[950.0]);
        scene.collect();
        scene.frame.commit();

        let bind = |scene: &mut Scene, texture: &Texture| {
            let item = &mut scene.cx.draw_lists[leaf].draw_items[0];
            item.kind.draw_call_mut().unwrap().texture_slots[0] = Some(texture.clone());
        };
        bind(&mut scene, &b);
        assert!(scene.compare_walk().intersects(strip(20)));
        bind(&mut scene, &a);
        scene.cx.textures[a.texture_id()].mark_content_changed();
        assert!(scene.compare_walk().intersects(strip(20)));
        // A write after collection is not acknowledged by this presentation.
        scene.cx.textures[a.texture_id()].mark_content_changed();
        scene.frame.commit();
        let repair = scene.compare_walk();
        assert!(repair.intersects(strip(20)) && !repair.intersects(strip(960)));
        assert_eq!(scene.frame.visited_headers, 1);
        scene.frame.commit();

        scene.cx.textures[a.texture_id()].mark_content_changed();
        for _ in 0..RESOURCE_HISTORY {
            scene.cx.textures[b.texture_id()].mark_content_changed();
        }
        let repair = scene.compare_walk();
        assert!(repair.intersects(strip(20)) && !repair.intersects(strip(960)));
        scene.frame.commit();

        // Both paint ordinals of a repeated list must be invalidated.
        scene.cx.draw_lists[scene.root.id()].append_sub_list(2, leaf);
        scene.compare_walk();
        scene.frame.commit();
        scene.cx.textures[a.texture_id()].mark_content_changed();
        assert!(scene.compare_walk().intersects(strip(20)));
        assert_eq!(scene.frame.visited_calls, 2);
    }

    #[test]
    fn sparse_preorder_falls_back_on_lost_history_and_recycled_descendants() {
        let mut scene = Scene::new();
        let mut leaves = scene.retained_leaves();
        for (i, list) in leaves.iter().enumerate() {
            scene.append(list.id(), &[if i == 31 { 950.0 } else { 10.0 }]);
        }
        scene.collect();
        scene.frame.commit();
        let moved = leaves[12].id();
        scene.cx.draw_lists[moved].draw_list_uniforms.view_shift.x = 300.0;
        let repair = scene.compare_walk();
        assert_eq!(scene.frame.visited_calls, 1);
        assert!(repair.intersects(strip(320)) && !repair.intersects(strip(960)));
        scene.frame.commit();
        scene.cx.draw_lists[moved].draw_list_uniforms.view_shift.x = 500.0;
        for i in 0..1100 { scene.cx.draw_lists[leaves[i % 2].id()].debug_id = LiveId(i as u64); }
        assert!(scene.compare_walk().intersects(strip(520)));
        scene.frame.commit();
        let removed = leaves.pop().unwrap();
        let slot = removed.id().index();
        drop(removed);
        let recycled = DrawList::new(&mut scene.cx);
        assert_eq!(recycled.id().index(), slot);
        scene.append(recycled.id(), &[500.0]);
        let repair = scene.compare_walk();
        assert!(repair.intersects(strip(960)) && !repair.intersects(strip(510)));
    }

    #[test]
    fn retained_collection_rechecks_shader_depth_and_dynamic_pixels() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        let first = DrawList::new(&mut scene.cx);
        let later = DrawList::new(&mut scene.cx);
        scene.cx.draw_lists[root].append_sub_list(1, first.id());
        scene.cx.draw_lists[root].append_sub_list(1, later.id());
        let mapping = scene.cx.draw_shaders[0].mapping.clone();
        scene.cx.draw_shaders.shaders.push(CxDrawShader {
            class_prop: LiveId(0), type_name: LiveId(0), os_shader_id: None, mapping,
        });
        let item = scene.append(first.id(), &[10.0]);
        item.kind.draw_call_mut().unwrap().draw_shader.draw_shader_id = 1;
        scene.append(later.id(), &[950.0]);
        let _leaves = scene.retained_leaves();
        scene.collect();
        scene.frame.commit();

        scene.cx.draw_shaders[1].os_shader_id = Some(1);
        let damage = scene.compare_walk();
        assert!(damage.intersects(strip(20)) && damage.intersects(strip(960)));
        assert!(!damage.intersects(strip(500)));
        scene.frame.commit();

        let check_dynamic = |scene: &mut Scene| {
            assert_eq!(scene.compare_walk(), DamageRegion::full(SIZE));
            scene.frame.commit();
            let item = &mut scene.cx.draw_lists[later.id()].draw_items[0];
            item.instances.as_mut().unwrap()[8] += 1.0;
            item.kind.draw_call_mut().unwrap().mark_instances_changed();
            assert_eq!(scene.compare_walk(), DamageRegion::full(SIZE));
            assert!(!scene.frame.should_cull(0, strip(500)));
            scene.frame.commit();
        };
        scene.cx.draw_shaders[1].mapping.uses_time = true;
        check_dynamic(&mut scene);
        scene.cx.draw_shaders[1].mapping.uses_time = false;
        let external = scene.cx.textures.alloc(crate::texture::TextureFormat::DepthD32 {
            size: crate::texture::TextureSize::Auto, initial: false,
        });
        let item = &mut scene.cx.draw_lists[first.id()].draw_items[0];
        item.kind.draw_call_mut().unwrap().texture_slots[0] = Some(external);
        check_dynamic(&mut scene);
    }

    #[test]
    fn sparse_list_skip_restores_depth_and_unknown_draws_veto_it() {
        let mut scene = Scene::new();
        let root = scene.root.id();
        let child = DrawList::new(&mut scene.cx);
        scene.cx.draw_lists[root].append_sub_list(1, child.id());
        scene.append(child.id(), &[10.0, 950.0]);
        scene.append(child.id(), &[10.0]);
        scene.append(root, &[500.0]);
        scene.collect();
        scene.frame.commit();

        let item = &mut scene.cx.draw_lists[root].draw_items[1];
        item.instances.as_mut().unwrap()[8] = 0.5;
        item.kind.draw_call_mut().unwrap().mark_instances_changed();
        let damage = scene.collect();
        let mut ordinal = 0;
        let mut bias = 0.0;
        assert!(scene.frame.skip_list(child.id(), damage.bounds(), &mut ordinal, &mut bias));
        let step = scene.cx.passes[scene.pass.pass_id()].zbias_step;
        assert_eq!((ordinal, bias), (2, step + step));
        scene.frame.commit();

        let item = &mut scene.cx.draw_lists[child.id()].draw_items[0];
        item.instances.as_mut().unwrap()[4] = f32::NAN;
        item.kind.draw_call_mut().unwrap().mark_instances_changed();
        assert_eq!(scene.collect(), DamageRegion::full(SIZE));
        scene.frame.commit();
        let item = &mut scene.cx.draw_lists[root].draw_items[1];
        item.instances.as_mut().unwrap()[8] = 1.0;
        item.kind.draw_call_mut().unwrap().mark_instances_changed();
        assert_eq!(scene.collect(), damage);
        assert!(!scene.frame.should_cull(0, strip(500)));
        assert!(!scene.frame.skip_list(child.id(), strip(500), &mut 0, &mut 0.0));
    }
}

const PASS_VIEW_FLOATS: usize = std::mem::size_of::<PassUniforms>() / 4 - 2; // exclude time and padding

#[derive(Clone, PartialEq)]
struct PaintState {
    size: [i32; 2],
    pass: PassId,
    clear: [u32; 5],
    dont_clear: bool,
    uniforms: [f32; PASS_VIEW_FLOATS],
    zbias_step: u32,
    shader_generation: u64,
    damage_epoch: u64,
}

#[derive(Clone, Copy, PartialEq)]
struct View {
    transform: Mat4,
    clip: Vec4,
    shift: [f32; 2],
}

impl From<&CxDrawListUniforms> for View {
    fn from(value: &CxDrawListUniforms) -> Self {
        Self {
            transform: value.view_transform,
            clip: value.view_clip,
            shift: [value.view_shift.x, value.view_shift.y],
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Resources {
    geometry_revision: u64,
    newest_revision: u64,
    external: bool,
}

impl Resources {
    fn collect(cx: &Cx, geometry: Option<GeometryId>, textures: &[Option<Texture>]) -> Self {
        let geometry_revision = geometry.map_or(0, |id| cx.geometries[id].visual_revision);
        let mut newest_revision = geometry_revision;
        let mut external = false;
        for texture in textures.iter().flatten() {
            let texture = &cx.textures[texture.texture_id()];
            newest_revision = newest_revision.max(texture.visual_revision);
            external |= texture.format.is_video() || texture.format.is_shared() || texture.format.is_depth();
        }
        Self { geometry_revision, newest_revision, external }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Batch {
    list: DrawListId,
    slot: usize,
    resources: Resources,
    geometry: Option<GeometryId>,
    shader: DrawShader,
    compiled: Option<usize>,
    uses_time: bool,
    zbias: u32,
    view: View,
}

#[derive(Clone, Copy, PartialEq)]
struct ItemState {
    batch: Batch,
    redraw_id: u64,
    revision: u64,
    lineage: u64,
    instance_len: usize,
}

impl ItemState {
    fn drawable(&self) -> bool {
        self.instance_len != 0 && self.batch.geometry.is_some() && self.batch.compiled.is_some()
    }
}

// A revision says the producer wrote to a batch, not which instances changed.
// Keep exact shader inputs only for bounded draws. Never retain texture handles:
// a presentation must not keep an unused atlas or render target alive.
#[derive(Clone, Default)]
struct Inputs {
    textures: SmallVec<[Option<TextureId>; 2]>,
    values: Vec<f32>,
    // Small calls use the item's own coverage, without a heap allocation.
    blocks: Vec<DamageRegion>,
}

const BLOCK_INSTANCES: usize = 64;

// A candidate can be replaced before presentation, or presented after the
// producer has already written its next frame. Own only the changed inputs;
// leave the committed snapshot untouched until the presenter acknowledges it.
#[derive(Clone, Default)]
struct InputUpdate {
    ordinal: usize,
    len: usize,
    writes: InstanceChanges,
    replace_blocks: bool,
    next: Inputs,
}

impl InputUpdate {
    fn capture(&mut self, bindings: impl Iterator<Item = Option<TextureId>>, uniforms: &[f32],
        instances: &[f32], changes: InstanceChanges, same_uniforms: bool,
    ) {
        self.next.textures.clear();
        self.next.textures.extend(bindings);
        self.len = uniforms.len() + instances.len();
        let mut writes = InstanceChanges::default();
        if !same_uniforms { writes.include(0, uniforms.len()); }
        for range in changes.ranges() {
            writes.include(uniforms.len() + range.start, uniforms.len() + range.end);
        }
        self.writes = writes;
        let values = &mut self.next.values;
        values.clear();
        values.reserve(writes.ranges().map(|r| r.len()).sum());
        for range in writes.ranges() {
            if range.start < uniforms.len() {
                values.extend_from_slice(&uniforms[range.start..range.end.min(uniforms.len())]);
            }
            if range.end > uniforms.len() {
                values.extend_from_slice(&instances[range.start.saturating_sub(uniforms.len())..range.end - uniforms.len()]);
            }
        }
    }

    fn commit(&mut self, current: &mut Inputs) {
        std::mem::swap(&mut current.textures, &mut self.next.textures);
        if self.replace_blocks {
            std::mem::swap(&mut current.blocks, &mut self.next.blocks);
        }
        if self.next.values.len() == self.len {
            std::mem::swap(&mut current.values, &mut self.next.values);
        } else {
            let mut staged = self.next.values.as_slice();
            current.values.truncate(self.len);
            for range in self.writes.ranges() {
                let (patch, rest) = staged.split_at(range.len());
                let end = range.end.min(current.values.len());
                current.values[range.start..end].copy_from_slice(&patch[..end - range.start]);
                current.values.extend_from_slice(&patch[end - range.start..]);
                staged = rest;
            }
            debug_assert_eq!(current.values.len(), self.len);
        }
        // A collapsed document must not pin its former peak indefinitely.
        let values = &mut current.values;
        if values.capacity() > 4096.max(values.len() * 4) {
            values.shrink_to_fit();
        }
    }
}

// A producer write may be undone by final alignment. Narrow its conservative
// ranges against the displayed bytes, including NaN payloads and signed zeros.
fn changed_values(a: &[f32], b: &[f32], candidates: InstanceChanges) -> InstanceChanges {
    let mut changed = InstanceChanges::default();
    let shared = a.len().min(b.len());
    for range in candidates.ranges() {
        let end = shared.min(range.end);
        if range.start >= end { continue; }
        let prev = &a[range.start..end];
        let next = &b[range.start..end];
        let blocks = prev.as_chunks::<16>().0.iter().zip(next.as_chunks::<16>().0);
        let first = blocks.take_while(|(x, y)| x.map(f32::to_bits) == y.map(f32::to_bits)).count() * 16;
        let mut slots = prev[first..].iter().zip(&next[first..]).enumerate();
        if let Some((start, _)) = slots.find(|(_, (x, y))| x.to_bits() != y.to_bits()) {
            let last = slots.rfind(|(_, (x, y))| x.to_bits() != y.to_bits()).map_or(start, |(i, _)| i);
            changed.include(range.start + first + start, range.start + first + last + 1);
        }
    }
    changed.include(shared, b.len());
    changed
}

fn same_bits(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.to_bits() == b.to_bits())
}

#[derive(Clone, Copy)]
struct Item {
    state: ItemState,
    subtree: Option<std::num::NonZeroUsize>,
    // None means unknown fragment coverage, never empty and never cullable.
    bounds: Option<DamageRegion>,
}

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
struct ShaderUse {
    id: usize,
    compiled: Option<usize>,
    uses_time: bool,
}

// Preorder ranges in two separate spaces: list headers (including empty lists)
// and paint ordinals (including uncompiled calls). Check the actual render
// tree, not codeflow parents: overlay composition can separate the two.
#[derive(Clone)]
struct Subtree {
    list: DrawListId,
    revision: u64,
    view: View,
    start: usize,
    end: usize,
    next_list: usize,
    zbias: u32,
    next_zbias: f32,
    bounds: DamageRegion,
    dynamic: bool,
    shaders: SmallVec<[ShaderUse; 2]>,
    resources: HashSet<Resource>,
}

impl ShaderUse {
    fn current(self, cx: &Cx) -> bool {
        let shader = &cx.draw_shaders[self.id];
        shader.os_shader_id == self.compiled && shader.mapping.uses_time == self.uses_time
    }
}

// Index the *displayed* preorder, not the codeflow ancestry. The write journal
// is only a filter: a write that left the list unchanged needn't invalidate
// its ancestors. Instanced subtrees and missed history use header validation.
#[derive(Clone, Default)]
struct SceneIndex {
    by_id: HashMap<DrawListId, usize>,
    shaders: HashSet<ShaderUse>,
    readers: HashMap<Resource, SmallVec<[usize; 1]>>,
    spare: Vec<HashSet<Resource>>,
    rebuild: bool,
    eligible: bool,
    pool: u64,
    epoch: u64,
    dirty: Vec<usize>,
}

impl SceneIndex {
    fn prepare(&mut self, cx: &Cx, trees: &[Subtree], retained: bool, resources_since: &mut Option<u64>) -> bool {
        let pool = cx.draw_lists.pool_id();
        let epoch = cx.draw_lists.mutation_epoch();
        let same_pool = std::mem::replace(&mut self.pool, pool) == pool;
        let since = std::mem::replace(&mut self.epoch, epoch);
        if !retained || !same_pool || trees.len() < 16 {
            self.rebuild = true;
            return false;
        }
        if self.rebuild {
            self.by_id.clear();
            self.shaders.clear();
            self.readers.clear();
            self.eligible = true;
            for (index, tree) in trees.iter().enumerate() {
                if tree.dynamic || self.by_id.insert(tree.list, index).is_some() {
                    self.eligible = false;
                    break;
                }
                self.shaders.extend(tree.shaders.iter().copied());
                for &resource in &tree.resources {
                    self.readers.entry(resource).or_default().push(index);
                }
            }
            self.rebuild = false;
        }
        if !self.eligible { return false; }
        let Some(changes) = cx.draw_lists.mutations_since(since) else { return false };
        if !self.shaders.iter().all(|shader| shader.current(cx)) {
            self.rebuild = true;
            return false;
        }
        self.dirty.clear();
        for id in changes {
            if let Some(&index) = self.by_id.get(&id) {
                self.dirty.push(index);
            }
        }
        self.dirty.sort_unstable();
        self.dirty.dedup();
        self.dirty.retain(|&index| !trees[index].unchanged(cx, None));
        if let Some(since) = *resources_since {
            let before = self.dirty.len();
            let complete = RESOURCE_WRITES.with_borrow(|writes| {
                let count = usize::try_from(writes.revision.checked_sub(since)?).ok()?;
                let start = writes.recent.len().checked_sub(count)?;
                for (i, resource) in writes.recent.range(start..).enumerate() {
                    let Some(readers) = self.readers.get(resource) else { continue };
                    // Expand a shared atlas only once, at its latest local write.
                    if resource.revision(cx)? == since + i as u64 + 1 {
                        self.dirty.extend_from_slice(readers);
                    }
                }
                Some(())
            });
            if complete.is_none() { return false; }
            if self.dirty.len() == before {
                *resources_since = None;
            } else {
                self.dirty.sort_unstable();
                self.dirty.dedup();
            }
        }
        true
    }

    // Rebinding a texture in one list must not force a whole-scene rebuild.
    // Compare unique dependencies once per rewritten list, not per draw call.
    fn update_readers(&mut self, index: usize, mut old: HashSet<Resource>, current: &HashSet<Resource>) {
        if !self.rebuild {
            for resource in old.difference(current) {
                let readers = self.readers.get_mut(resource).unwrap();
                readers.retain(|reader| *reader != index);
                if readers.is_empty() { self.readers.remove(resource); }
            }
            for &resource in current.difference(&old) {
                self.readers.entry(resource).or_default().push(index);
            }
        }
        old.clear();
        self.spare.push(old);
    }

    fn clean(&self, start: usize, end: usize) -> bool {
        let next = self.dirty.partition_point(|&dirty| dirty < start);
        self.dirty.get(next).is_none_or(|&dirty| dirty >= end)
    }
}

impl Subtree {
    fn unchanged(&self, cx: &Cx, since: Option<u64>) -> bool {
        let Some(list) = cx.draw_lists.checked_index(self.list) else { return false };
        if self.dynamic || self.revision != list.draw_items.paint_revision()
            || self.view != View::from(&list.draw_list_uniforms)
        {
            return false;
        }
        // Compilation can complete without advancing the live shader generation.
        if !self.shaders.iter().all(|used| used.current(cx)) { return false; }
        // Only inspect unique dependencies after a resource write. An unrelated
        // texture update need not touch a single batch in this list.
        if let Some(since) = since {
            for resource in &self.resources {
                if resource.revision(cx).is_none_or(|revision| revision > since) { return false; }
            }
        }
        true
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum FullDamageReason {
    NoBaseline,
    PaintStateChanged,
    LoadExistingColor,
    ExternalTexture,
    TimeUniform,
    UnknownBounds,
    EmptyDamage,
    SceneCoverage,
}

struct CollectedDamage {
    region: DamageRegion,
    reason: Option<FullDamageReason>,
    input_updates: usize,
    lists: usize,
    verified_to: usize,
    indexed: bool,
    resources_since: Option<u64>,
    headers: usize,
    reused: usize,
}

impl CollectedDamage {
    fn full<const EXPLAIN: bool>(&mut self, full: DamageRect, reason: FullDamageReason) {
        if EXPLAIN && self.region != DamageRegion::single(full) {
            self.reason = Some(reason);
        }
        self.region = DamageRegion::single(full);
    }

    fn add<const EXPLAIN: bool>(&mut self, bounds: Option<DamageRegion>, full: DamageRect) {
        if let Some(bounds) = bounds {
            self.region.include(bounds);
        } else {
            self.full::<EXPLAIN>(full, FullDamageReason::UnknownBounds);
        }
    }
}

/// Every backend must consume the same paint ordinals, even for a draw
/// whose shader was not compiled. Skipping a list advances its bias as well.
pub(crate) struct DamageCursor<'a> {
    frame: &'a DamageFrame,
    rect: DamageRect,
    ordinal: usize,
}

impl<'a> DamageCursor<'a> {
    pub fn new((frame, rect): (&'a DamageFrame, DamageRect)) -> Self {
        Self { frame, rect, ordinal: 0 }
    }

    pub fn skip_list(&mut self, id: DrawListId, zbias: &mut f32) -> bool {
        self.frame.skip_list(id, self.rect, &mut self.ordinal, zbias)
    }

    pub fn cull_next(&mut self) -> bool {
        let cull = self.frame.should_cull(self.ordinal, self.rect);
        self.ordinal += 1;
        cull
    }

    /// After `cull_next`, trim the submitted instance stream to whole blocks.
    /// Keep the intervening blocks in paint order; no extra draw or bias step.
    pub(crate) fn instance_range(&self, count: usize) -> std::ops::Range<usize> {
        if count <= BLOCK_INSTANCES { return 0..count; }
        let blocks = self.frame.block_bounds(self.ordinal - 1);
        if blocks.is_empty() { return 0..count; }
        let Some(first) = blocks.iter().position(|bounds| bounds.intersects(self.rect)) else { return 0..0; };
        let last = blocks.iter().rposition(|bounds| bounds.intersects(self.rect)).unwrap();
        first * BLOCK_INSTANCES..count.min((last + 1) * BLOCK_INSTANCES)
    }
}

#[derive(Clone, Default)]
pub(crate) struct DamageFrame {
    previous_state: Option<PaintState>,
    pending_state: Option<PaintState>,
    // A skipped range stays in place, including its committed input snapshots.
    // The undo log owns only overwritten ordinals until presentation succeeds.
    items: Vec<Item>,
    pending_len: usize,
    undo: Vec<(usize, Item)>,
    subtrees: Vec<Subtree>,
    index: SceneIndex,
    #[cfg(test)]
    visited_calls: usize,
    #[cfg(test)]
    visited_headers: usize,
    projected: usize,
    previous_resources: u64,
    pending_resources: u64,
    inputs: Vec<Inputs>,
    // Only modified batches need a second buffer before successful presentation.
    updates: Vec<InputUpdate>,
}

impl DamageFrame {
    pub fn invalidate(&mut self) {
        *self = Self::default();
    }

    /// Accept the equivalent CPU scene without advancing the swap chain or
    /// changing the content revision of a render target.
    pub(crate) fn commit_unchanged(&mut self, cx: &Cx) {
        self.commit();
        if let Some(trace) = &cx.frame_trace { trace.skipped_pass(); }
    }

    pub fn commit(&mut self) {
        self.inputs.resize_with(self.pending_len, Inputs::default);
        // Keep scratch for small recurring edits, not a second copy of the
        // previous scene or a large one-off replacement.
        let mut scratch = 64 * 1024 / std::mem::size_of::<f32>();
        for update in &mut self.updates {
            update.commit(&mut self.inputs[update.ordinal]);
            let blocks = &mut update.next.blocks;
            let block_cost = blocks.capacity() * std::mem::size_of::<DamageRegion>() / std::mem::size_of::<f32>();
            if block_cost <= scratch {
                scratch -= block_cost;
                blocks.clear();
            } else {
                *blocks = Vec::new();
            }
            let values = &mut update.next.values;
            if values.capacity() <= scratch {
                scratch -= values.capacity();
                values.clear();
            } else {
                *values = Vec::new();
            }
        }
        self.items.truncate(self.pending_len);
        self.undo.clear();
        self.previous_state = self.pending_state.take();
        self.previous_resources = self.pending_resources;
    }

    /// A retained list may contain many batches outside the scissor. Restore
    /// the exact accumulated f32 bias, including non-compiled shader slots.
    pub fn skip_list(&self, list: DrawListId, repair: DamageRect, ordinal: &mut usize, zbias: &mut f32) -> bool {
        let Some(index) = self.items[..self.pending_len].get(*ordinal).and_then(|item| item.subtree) else { return false };
        let subtree = &self.subtrees[index.get() - 1];
        if subtree.list != list || subtree.bounds.intersects(repair) { return false; }
        *ordinal = subtree.end;
        *zbias = subtree.next_zbias;
        true
    }

    fn block_bounds(&self, index: usize) -> &[DamageRegion] {
        if self.pending_state.is_some() {
            if let Ok(i) = self.updates.binary_search_by_key(&index, |update| update.ordinal) {
                if self.updates[i].replace_blocks { return &self.updates[i].next.blocks; }
            }
        }
        &self.inputs[index].blocks
    }

    // A split only pays when it saves more than another trip through the same
    // batches. Count shared draws, discounting those a merged scissor would add.
    pub(crate) fn replay_region(&self, region: DamageRegion) -> DamageRegion {
        let [a, b] = region.0;
        if b.is_empty() { return region; }
        let bounds = region.bounds();
        let saved = bounds.area() - region.area();
        // Skip the cost walk when even duplicating every call would be cheap.
        const DRAW_PIXELS: u64 = 128;
        if self.pending_len as u64 * DRAW_PIXELS <= saved { return region; }
        let mut extra = 0i64;
        for item in &self.items[..self.pending_len] {
            let Some(coverage) = item.bounds else { extra += 1; continue; };
            if coverage.intersects(a) && coverage.intersects(b) {
                extra += 1;
            } else if !coverage.intersects(a) && !coverage.intersects(b) && coverage.intersects(bounds) {
                extra -= 1;
            }
        }
        if extra.max(0) as u64 * DRAW_PIXELS > saved { DamageRegion::single(bounds) } else { region }
    }

    pub fn should_cull(&self, index: usize, repair: DamageRect) -> bool {
        index < self.pending_len && self.items[index].bounds.is_some_and(|bounds| !bounds.intersects(repair))
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn log_pixel(&self, cx: &Cx, frame: u64, (x, y): (i32, i32), repair: DamageRect) {
        let pixel = DamageRect { x0: x, y0: y, x1: x + 1, y1: y + 1 };
        let mut undo = self.undo.iter().peekable();
        for (index, item) in self.items[..self.pending_len].iter().enumerate() {
            let old = undo.next_if(|(ordinal, _)| *ordinal == index)
                .map(|(_, old)| old).or_else(|| (index < self.inputs.len()).then_some(item));
            if item.bounds.is_none_or(|bounds| bounds.intersects(pixel))
                || old.is_some_and(|old| old.bounds.is_none_or(|bounds| bounds.intersects(pixel)))
            {
                let state = item.state.batch;
                let shader = &cx.draw_shaders[state.shader.draw_shader_id];
                log_oracle(format_args!("psess_damage item frame={frame} ordinal={index} list={:?} slot={} shader={}:{} bounds={:?} old_bounds={:?} changed={} culled={}",
                    state.list, state.slot, shader.type_name, shader.class_prop, item.bounds, old.map(|old| old.bounds),
                    old.is_none_or(|old| old.state != item.state), self.should_cull(index, repair)));
            }
        }
    }

    pub fn collect(&mut self, cx: &Cx, pass: PassId, root: DrawListId, size: [i32; 2], clear: [u32; 5]) -> DamageRegion {
        self.collect_inner::<false>(cx, pass, root, size, clear).0
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn collect_detailed(&mut self, cx: &Cx, pass: PassId, root: DrawListId, size: [i32; 2], clear: [u32; 5]) -> (DamageRegion, Option<FullDamageReason>) {
        self.collect_inner::<true>(cx, pass, root, size, clear)
    }

    fn collect_inner<const EXPLAIN: bool>(&mut self, cx: &Cx, pass: PassId, root: DrawListId, size: [i32; 2], clear: [u32; 5]) -> (DamageRegion, Option<FullDamageReason>) {
        let draw_pass = &cx.passes[pass];
        let state = PaintState {
            size,
            pass,
            clear,
            dont_clear: draw_pass.dont_clear,
            uniforms: draw_pass.pass_uniforms.as_slice()[..PASS_VIEW_FLOATS].try_into().unwrap(),
            zbias_step: draw_pass.zbias_step.to_bits(),
            shader_generation: cx.draw_shaders.generation,
            damage_epoch: draw_pass.damage_epoch,
        };
        let full = DamageRect::full(size);
        let has_baseline = self.previous_state.as_ref() == Some(&state);
        let mut damage = CollectedDamage {
            input_updates: 0,
            lists: 0,
            verified_to: 0,
            indexed: false,
            resources_since: None,
            headers: 0,
            reused: 0,
            region: if has_baseline { DamageRegion::default() } else { DamageRegion::single(full) },
            reason: (EXPLAIN && !has_baseline).then_some(if self.previous_state.is_some() {
                FullDamageReason::PaintStateChanged
            } else {
                FullDamageReason::NoBaseline
            }),
        };
        if self.pending_state.is_some() {
            // An unpresented candidate is not a baseline. Restore touched items
            // and rebuild the optional list index against the committed scene.
            for (ordinal, old) in self.undo.drain(..) {
                self.items[ordinal] = old;
            }
            self.items.truncate(self.inputs.len());
        }
        self.pending_len = 0;
        self.projected = 0;
        #[cfg(test)]
        { self.visited_calls = 0; }
        self.pending_resources = RESOURCE_WRITES.with_borrow(|writes| writes.revision);
        damage.resources_since = (self.previous_resources != self.pending_resources).then_some(self.previous_resources);
        damage.indexed = self.index.prepare(cx, &self.subtrees,
            has_baseline && self.pending_state.is_none(), &mut damage.resources_since);
        if damage.indexed { damage.headers = self.index.dirty.len(); }
        if !draw_pass.dont_clear {
            self.collect_list::<EXPLAIN>(cx, pass, root, full, has_baseline, &mut damage, &mut 0.0);
        }
        #[cfg(test)]
        { self.visited_headers = damage.headers; }
        if self.subtrees.len() != damage.lists { self.index.rebuild = true; }
        self.subtrees.truncate(damage.lists);
        self.updates.truncate(damage.input_updates);
        if let Some(trace) = &cx.frame_trace {
            let bytes = self.updates.iter().map(|update| update.next.values.len() * std::mem::size_of::<f32>()).sum();
            trace.damage(self.projected, bytes, damage.headers, damage.reused);
        }
        if has_baseline && damage.region != DamageRegion::single(full) {
            // Order is significant even if only depth bias changed. Comparison at the
            // paint ordinal conservatively damages the entire changed part of the sequence.
            for old in &self.items[self.pending_len..] {
                damage.add::<EXPLAIN>(old.bounds, full);
            }
        }
        self.pending_state = Some(state);
        // An empty region is a skip only for a tracked widget repaint. Native
        // exposure, retries, and explicit repaint requests still need pixels.
        if draw_pass.dont_clear {
            damage.full::<EXPLAIN>(full, FullDamageReason::LoadExistingColor);
        } else if damage.region.bounds().is_empty() && !draw_pass.tracked_redraw {
            damage.full::<EXPLAIN>(full, FullDamageReason::EmptyDamage);
        }
        let region = self.replay_region(damage.region.compact());
        let reason = (EXPLAIN && region == DamageRegion::single(full))
            .then_some(damage.reason.unwrap_or(FullDamageReason::SceneCoverage));
        (region, reason)
    }

    fn collect_list<const EXPLAIN: bool>(&mut self, cx: &Cx, pass_id: PassId, id: DrawListId, full: DamageRect, has_baseline: bool, damage: &mut CollectedDamage, zbias: &mut f32) -> DamageRegion {
        let Some(list) = cx.draw_lists.checked_index(id) else { return DamageRegion::default() };
        let start = self.pending_len;
        let index = damage.lists;
        // A replaced candidate's index is scratch only, not presentation proof.
        if has_baseline && self.pending_state.is_none() {
            if let Some(tree) = self.subtrees.get(index).filter(|tree| {
                tree.list == id && tree.start == start && tree.zbias == zbias.to_bits()
            }) {
                // If a descendant invalidates this range, earlier siblings are
                // already proven. Never rescan the prefix at every nesting level.
                let clean = if damage.indexed {
                    self.index.clean(index, tree.next_list)
                } else {
                    damage.verified_to = damage.verified_to.max(index);
                    while damage.verified_to < tree.next_list {
                        damage.headers += 1;
                        if !self.subtrees[damage.verified_to].unchanged(cx, damage.resources_since) { break; }
                        damage.verified_to += 1;
                    }
                    damage.verified_to >= tree.next_list
                };
                if clean {
                    damage.reused += tree.next_list - index;
                    // The first draw can also start a rebuilt ancestor's range.
                    // Keep only replay indices owned by this retained subtree.
                    if start < tree.end && self.items[start].subtree.is_some_and(|slot| slot.get() <= index) {
                        self.items[start].subtree = None;
                    }
                    damage.lists = tree.next_list;
                    self.pending_len = tree.end;
                    *zbias = tree.next_zbias;
                    return tree.bounds;
                }
            }
        }

        let view = View::from(&list.draw_list_uniforms);
        let revision = list.draw_items.paint_revision();
        let mut coverage = DamageRegion::default();
        let mut tree = Subtree {
            list: id, revision, view, start, end: start, next_list: index + 1,
            zbias: zbias.to_bits(), next_zbias: *zbias, bounds: coverage, dynamic: false,
            shaders: SmallVec::new(), resources: HashSet::new(),
        };
        let mut collect_resources = true;
        let mut previous = None;
        if index == self.subtrees.len() {
            self.index.rebuild = true;
            self.subtrees.push(tree);
        } else {
            let old = &mut self.subtrees[index];
            if old.list != id || old.dynamic { self.index.rebuild = true; }
            std::mem::swap(&mut tree.shaders, &mut old.shaders);
            tree.shaders.clear();
            tree.resources = std::mem::take(&mut old.resources);
            if self.index.rebuild || !self.index.eligible {
                tree.resources.clear();
            } else if old.revision == revision {
                // A resource write, new depth bias or view doesn't rebind a draw.
                collect_resources = false;
            } else {
                let spare = self.index.spare.pop().unwrap_or_default();
                previous = Some(std::mem::replace(&mut tree.resources, spare));
            }
            *old = tree;
        }
        damage.lists += 1;
        let pass = &cx.passes[pass_id];
        let mut unknown_in_list = false;
        let mut list_changed = false;
        let whole = DamageRegion::single(full);
        for slot in 0..list.draw_items.len() {
            let item = &list.draw_items[slot];
            if let Some(child) = item.sub_list() {
                let child = self.collect_list::<EXPLAIN>(cx, pass_id, child, full, has_baseline, damage, zbias);
                coverage.include(child);
                continue;
            }
            let Some(call) = item.draw_call() else { continue; };
            #[cfg(test)]
            { self.visited_calls += 1; }
            let ordinal = self.pending_len;
            let old = has_baseline.then(|| self.items.get(ordinal)).flatten();
            let shader = &cx.draw_shaders[call.draw_shader.draw_shader_id];
            let mapping = &shader.mapping;
            let textures = &call.texture_slots[..mapping.textures.len()];
            let bindings = textures.iter().map(|t| t.as_ref().map(Texture::texture_id));
            let tree = &mut self.subtrees[index];
            let used = ShaderUse {
                id: call.draw_shader.draw_shader_id, compiled: shader.os_shader_id, uses_time: mapping.uses_time,
            };
            if !tree.shaders.contains(&used) {
                tree.shaders.push(used);
                if !self.index.rebuild && !self.index.shaders.contains(&used) {
                    self.index.rebuild = true;
                }
            }
            if collect_resources {
                if let Some(id) = call.geometry_id { tree.resources.insert(Resource::Geometry(id.0)); }
                for texture in textures.iter().flatten() {
                    tree.resources.insert(Resource::Texture(texture.texture_id().0));
                }
            }
            let same_bindings = old.is_some() && bindings.clone().eq(self.inputs[ordinal].textures.iter().copied());
            let retained = old.filter(|old| {
                damage.resources_since.is_none() && same_bindings && old.state.batch.geometry == call.geometry_id
            });
            let resources = retained.map_or_else(
                || Resources::collect(cx, call.geometry_id, textures),
                |old| old.state.batch.resources,
            );
            let (instances, lineage) = item.instances.as_ref().map_or((&[][..], 0), |buffer| {
                (buffer.as_slice(), buffer.lineage())
            });
            let batch = Batch {
                list: id, slot, resources, geometry: call.geometry_id, shader: call.draw_shader,
                compiled: shader.os_shader_id, uses_time: mapping.uses_time, zbias: zbias.to_bits(), view,
            };
            let state = ItemState {
                batch, redraw_id: item.redraw_id, revision: call.visual_revision, lineage, instance_len: instances.len(),
            };
            if shader.os_shader_id.is_some() {
                *zbias += pass.zbias_step;
            }
            let dynamic = state.drawable() && (resources.external || mapping.uses_time);
            if dynamic {
                tree.dynamic = true;
                self.index.rebuild = true;
                let reason = if resources.external { FullDamageReason::ExternalTexture } else { FullDamageReason::TimeUniform };
                damage.full::<EXPLAIN>(full, reason);
            }
            let changed = !same_bindings || old.is_none_or(|old| old.state != state);
            let bounds = if !changed {
                old.unwrap().bounds
            } else {
                let uniforms = &call.user_uniforms[..mapping.user_uniforms.total_slots];
                let prior = old.filter(|old| {
                    state.drawable() && !dynamic && old.bounds.is_some() && old.state.drawable()
                        && old.state.batch.shader == batch.shader
                });
                let (same_uniforms, prev_instances, changes) = if let Some(old) = prior {
                    let (prev_uniforms, prev_instances) = self.inputs[ordinal].values.split_at(uniforms.len());
                    let buffer = item.instances.as_ref().unwrap();
                    let candidates = buffer.changes_since(old.state.lineage, prev_instances.len());
                    let changes = changed_values(prev_instances, instances, candidates);
                    buffer.refine_upload(old.state.lineage, prev_instances.len(), changes);
                    (same_bits(prev_uniforms, uniforms), prev_instances, changes)
                } else {
                    let mut changes = InstanceChanges::default();
                    changes.include(0, instances.len());
                    (false, &[][..], changes)
                };
                let same_instances = changes.is_empty() && instances.len() == prev_instances.len();
                let same_values = same_uniforms && same_instances;
                let same_batch = same_bindings && prior.is_some_and(|old| old.state.batch == batch);
                // A new transform, clip, shader or geometry invalidates the
                // projection cache. Color and texture updates need not do so.
                let reusable = prior.filter(|old| {
                    let prev = old.state.batch;
                    prev.geometry == batch.geometry && prev.resources.geometry_revision == resources.geometry_revision
                        && prev.view == batch.view && prev.compiled == batch.compiled
                });
                let track_instances = same_batch && same_uniforms && !same_instances && damage.region != whole;
                let mut delta = DamageRegion::default();
                let next = damage.input_updates;
                if self.updates.len() == next { self.updates.push(InputUpdate::default()); }
                let update = &mut self.updates[next];
                update.next.blocks.clear();
                update.replace_blocks = reusable.is_none() || !same_instances;
                let bounds = if !state.drawable() {
                    Some(DamageRegion::default())
                } else if dynamic {
                    None
                } else if !update.replace_blocks {
                    old.unwrap().bounds
                } else {
                    let previous = reusable.map(|old| PreviousProjection {
                        instances: prev_instances,
                        bounds: old.bounds.unwrap(),
                        blocks: &self.inputs[ordinal].blocks,
                        changes,
                    });
                    item_bounds(mapping, instances, &cx.geometries[batch.geometry.unwrap()], view,
                        &pass.pass_uniforms, full, previous, &mut update.next.blocks, &mut delta, &mut self.projected)
                };
                if !(same_batch && same_values) {
                    // Only discount the resource stamp if *every* write since
                    // presentation is covered by the audited glyph footprint.
                    // Geometry, bindings, view and paint order must still match.
                    let glyphs = if damage.region != whole && !same_batch && same_uniforms && same_bindings
                        && bounds.is_some() && mapping.glyph_sampling.is_some() && reusable.is_some_and(|old| {
                            let mut previous = old.state.batch;
                            previous.resources.newest_revision = resources.newest_revision;
                            previous == batch
                        })
                    {
                        glyph_damage(cx, mapping, textures, self.previous_resources, uniforms, instances,
                            &cx.geometries[batch.geometry.unwrap()], view, &pass.pass_uniforms, full, &mut self.projected)
                    } else { None };
                    if let Some(glyphs) = glyphs {
                        list_changed |= !same_instances || !glyphs.bounds().is_empty();
                        damage.region.include(glyphs);
                        damage.region.include(delta);
                    } else {
                        list_changed = true;
                        if damage.region != whole {
                            if track_instances && bounds.is_some() {
                                damage.region.include(delta);
                            } else {
                                damage.add::<EXPLAIN>(bounds, full);
                                if let Some(old) = old { damage.add::<EXPLAIN>(old.bounds, full); }
                            }
                        }
                    }
                }
                let store_values = state.drawable() && bounds.is_some();
                let reuse_values = if store_values { same_values } else {
                    old.is_some() && self.inputs[ordinal].values.is_empty()
                };
                let replace_cache = update.replace_blocks && (!update.next.blocks.is_empty()
                    || self.inputs.get(ordinal).is_some_and(|old| !old.blocks.is_empty()));
                if !same_bindings || !reuse_values || replace_cache {
                    update.ordinal = ordinal;
                    if store_values {
                        update.capture(bindings, uniforms, instances, changes, same_uniforms);
                    } else {
                        update.next.blocks.clear();
                        update.capture(bindings, &[], &[], InstanceChanges::default(), false);
                    }
                    damage.input_updates += 1;
                }
                bounds
            };
            unknown_in_list |= bounds.is_none();
            coverage.include(bounds.unwrap_or(whole));
            if changed {
                let next = Item { state, bounds, subtree: None };
                if let Some(slot) = self.items.get_mut(ordinal) {
                    self.undo.push((ordinal, std::mem::replace(slot, next)));
                } else {
                    self.items.push(next);
                }
            } else {
                self.items[ordinal].subtree = None;
            }
            self.pending_len += 1;
        }
        if unknown_in_list && list_changed {
            damage.full::<EXPLAIN>(full, FullDamageReason::UnknownBounds);
        }
        let tree = &mut self.subtrees[index];
        if let Some(previous) = previous {
            self.index.update_readers(index, previous, &tree.resources);
        }
        tree.end = self.pending_len;
        tree.next_list = damage.lists;
        tree.next_zbias = *zbias;
        tree.bounds = coverage;
        // Nested lists can begin at the same ordinal. Index the innermost
        // cullable one for O(1) lookup by the renderer.
        if tree.end - start > 1 && coverage != whole && self.items[start].subtree.is_none() {
            self.items[start].subtree = std::num::NonZeroUsize::new(index + 1);
        }
        coverage
    }
}

struct PreviousProjection<'a> {
    instances: &'a [f32],
    bounds: DamageRegion,
    blocks: &'a [DamageRegion],
    changes: InstanceChanges,
}

fn glyph_damage(cx: &Cx, mapping: &CxDrawShaderMapping, textures: &[Option<Texture>], since: u64,
    uniforms: &[f32], instances: &[f32], geometry: &CxGeometry, view: View, pass: &PassUniforms,
    full: DamageRect, projected: &mut usize,
) -> Option<DamageRegion> {
    let glyph = mapping.glyph_sampling?;
    let mut updates = [None, None];
    for (slot, binding) in textures.iter().enumerate() {
        let Some(binding) = binding else { continue };
        let texture = &cx.textures[binding.texture_id()];
        if texture.visual_revision <= since { continue; }
        let (w, h) = texture.format.vec_width_height()?;
        let offset = glyph.atlas_sizes[slot];
        if uniforms[offset..offset + 2] != [w as f32, h as f32] { return None; }
        updates[slot] = Some((texture.atlas_patches.as_ref()?.after(since)?, w as f32, h as f32));
    }
    let project = item_projector(mapping, geometry, &view, pass, full)?;
    let mut damage = DamageRegion::default();
    for instance in instances.chunks_exact(mapping.instances.total_slots) {
        let slot = match instance[glyph.sampler] {
            0.0 => 0,
            1.0 => 1,
            _ => return None,
        };
        let Some((patches, width, height)) = &updates[slot] else { continue };
        let (x0, y0) = (instance[glyph.min], instance[glyph.min + 1]);
        let (x1, y1) = (instance[glyph.max], instance[glyph.max + 1]);
        if !(0.0 <= x0 && x1 <= 1.0 && (x1 - x0) * width >= 1.0
            && 0.0 <= y0 && y1 <= 1.0 && (y1 - y0) * height >= 1.0)
        {
            return None;
        }
        // The shader clamps the bilinear footprint inside the padded slot.
        // Adjacent slots share an edge but never sample each other's texels.
        if patches.clone().any(|p| x0 < p[2] && p[0] < x1 && y0 < p[3] && p[1] < y1) {
            *projected += 1;
            damage.add(project(instance)?);
        }
    }
    Some(damage)
}

fn item_projector<'a>(mapping: &CxDrawShaderMapping, geometry: &CxGeometry, view: &'a View,
    pass: &'a PassUniforms, full: DamageRect,
) -> Option<impl Fn(&[f32]) -> Option<DamageRect> + 'a> {
    if !mapping.fragments_bounded_by_clip { return None; }
    let clip = mapping.draw_clip?;
    let position = mapping.rect_pos?;
    let size = mapping.rect_size?;
    // Each audited vertex shader clamps the vertex to draw_clip, followed by
    // view_shift and view_clip. The unit quad further bounds it by the instance rect.
    let unit_quad = mapping.geometries.total_slots == 2
        && geometry.vertices.iter().all(|v| (0.0..=1.0).contains(v));
    let [sx, sy] = view.shift;
    let [vx0, vy0, vx1, vy1] = [view.clip.x, view.clip.y, view.clip.z, view.clip.w];
    if ![sx, sy, vx0, vy0, vx1, vy1].into_iter().all(f32::is_finite)
        || vx0 > vx1 || vy0 > vy1
    {
        return None;
    }
    let project = rect_projector(&view.transform, pass, full)?;
    Some(move |instance: &[f32]| -> Option<DamageRect> {
        let [mut x0, mut y0, mut x1, mut y1] = *<&[f32; 4]>::try_from(instance.get(clip..clip + 4)?).ok()?;
        if ![x0, y0, x1, y1].into_iter().all(f32::is_finite) || x0 > x1 || y0 > y1 {
            return None;
        }
        if unit_quad {
            let x = *instance.get(position)?;
            let y = *instance.get(position + 1)?;
            let right = x + instance.get(size)?;
            let bottom = y + instance.get(size + 1)?;
            if ![x, y, right, bottom].into_iter().all(bounded_coordinate) { return None; }
            (x0, x1) = (x.min(right).clamp(x0, x1), x.max(right).clamp(x0, x1));
            (y0, y1) = (y.min(bottom).clamp(y0, y1), y.max(bottom).clamp(y0, y1));
        }
        let x0 = (x0 + sx).clamp(vx0, vx1);
        let y0 = (y0 + sy).clamp(vy0, vy1);
        let x1 = (x1 + sx).clamp(vx0, vx1);
        let y1 = (y1 + sy).clamp(vy0, vy1);
        project(x0, y0, x1, y1)
    })
}

fn rect_projector<'a>(transform: &'a Mat4, pass: &'a PassUniforms, full: DamageRect)
    -> Option<impl Fn(f32, f32, f32, f32) -> Option<DamageRect> + 'a>
{
    let matrices = [transform, &pass.camera_view, &pass.camera_projection];
    if !matrices.iter().all(|matrix| xy_affine(matrix)) { return None; }
    let axis_aligned = matrices.iter().all(|matrix| matrix.v[1] == 0.0 && matrix.v[4] == 0.0);
    Some(move |x0, y0, x1, y1| {
        // Orthographic UI passes only need opposite corners, even with a
        // reflected axis. Keep the shader's matrix order and intermediate checks.
        let point = |mut x: f32, mut y: f32| {
            for matrix in matrices {
                if !bounded_coordinate(x) || !bounded_coordinate(y) { return None; }
                let m = &matrix.v;
                (x, y) = if axis_aligned {
                    (m[0] * x + m[12], m[5] * y + m[13])
                } else {
                    (m[0] * x + m[4] * y + m[12], m[1] * x + m[5] * y + m[13])
                };
            }
            let x = (x + 1.0) * full.x1 as f32 * 0.5;
            let y = (y + 1.0) * full.y1 as f32 * 0.5;
            if !bounded_coordinate(x) || !bounded_coordinate(y) { return None; }
            Some((x, y))
        };
        let (ax, ay) = point(x0, y0)?;
        let (bx, by) = point(x1, y1)?;
        let (mut left, mut top) = (ax.min(bx), ay.min(by));
        let (mut right, mut bottom) = (ax.max(bx), ay.max(by));
        if !axis_aligned {
            for (x, y) in [point(x1, y0)?, point(x0, y1)?] {
                left = left.min(x);
                top = top.min(y);
                right = right.max(x);
                bottom = bottom.max(y);
            }
        }
        // Cover rasterization and small f32/driver rounding differences at the edge.
        const GUARD: i32 = 2;
        Some(DamageRect {
            x0: (left.floor() as i32 - GUARD).clamp(0, full.x1),
            y0: (top.floor() as i32 - GUARD).clamp(0, full.y1),
            x1: (right.ceil() as i32 + GUARD).clamp(0, full.x1),
            y1: (bottom.ceil() as i32 + GUARD).clamp(0, full.y1),
        })
    })
}

fn item_bounds(mapping: &CxDrawShaderMapping, instances: &[f32], geometry: &CxGeometry, view: View, pass: &PassUniforms,
    full: DamageRect, previous: Option<PreviousProjection<'_>>, blocks: &mut Vec<DamageRegion>,
    delta: &mut DamageRegion, projected: &mut usize,
) -> Option<DamageRegion> {
    let stride = mapping.instances.total_slots;
    if stride == 0 || instances.len() % stride != 0 { return None; }
    let project = item_projector(mapping, geometry, &view, pass, full)?;
    let block_size = stride * BLOCK_INSTANCES;
    let cache = instances.len() > block_size;
    let mut coverage = DamageRegion::default();
    let old = previous.as_ref().map_or(&[][..], |p| p.instances);
    let old_block = |index: usize| {
        let p = previous.as_ref()?;
        if old.len() <= block_size { return (index == 0).then_some(p.bounds); }
        p.blocks.get(index).copied()
    };
    if cache { blocks.reserve(instances.len().div_ceil(block_size)); }
    for (index, chunk) in instances.chunks(block_size).enumerate() {
        let start = index * block_size;
        let end = start + chunk.len();
        let common_end = old.len().min(end);
        let prefix = old_block(index).filter(|_| {
            old.len().min(start + block_size) <= end
                && !previous.as_ref().unwrap().changes.intersects(start, common_end)
        });
        let mut block = prefix.unwrap_or_default();
        let first = if prefix.is_some() { common_end } else { start };
        for offset in (first..end).step_by(stride) {
            *projected += 1;
            let instance = &instances[offset..offset + stride];
            let rect = project(instance)?;
            block.add(rect);
            if let Some(prev) = &previous {
                if offset < old.len() {
                    let prior = &old[offset..offset + stride];
                    if !prev.changes.intersects(offset, offset + stride) || same_bits(instance, prior) { continue; }
                    *projected += 1;
                    delta.add(project(prior)?);
                }
                delta.add(rect);
            }
        }
        if cache { blocks.push(block); }
        coverage.include(block);
    }
    // A truncated last block straddles the boundary. Entire removed blocks
    // already have exact conservative coverage in the committed snapshot.
    let mut offset = instances.len();
    while offset < old.len() {
        if offset % block_size == 0 {
            delta.include(old_block(offset / block_size)?);
            offset += block_size;
        } else {
            *projected += 1;
            delta.add(project(&old[offset..offset + stride])?);
            offset += stride;
        }
    }
    Some(coverage)
}

fn bounded_coordinate(value: f32) -> bool {
    value.abs() <= 32768.0
}

fn xy_affine(matrix: &Mat4) -> bool {
    let m = &matrix.v;
    m[3] == 0.0 && m[7] == 0.0 && m[8] == 0.0 && m[9] == 0.0 && m[11] == 0.0 && m[15] == 1.0
        && [m[0], m[1], m[4], m[5]].into_iter().all(|v| v.abs() <= 4.0)
        && m.iter().copied().all(bounded_coordinate)
}
