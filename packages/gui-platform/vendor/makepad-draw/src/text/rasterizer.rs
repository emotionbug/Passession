use super::{
    font::{Font, GlyphId},
    font_atlas::{ColorAtlas, GlyphImageKey, GrayscaleAtlas},
    font_face::FontFace,
    fonts::Fonts,
    geom::{Point, Rect, Size},
    glyph_outline::GlyphOutline,
    glyph_raster_image::COLOR_PADDING,
    image::{Bgra, Image},
    layouter::LaidoutRow,
    sdfer::{self, Sdfer},
};
use ::sdfer::{Image2d, Unorm8};
use makepad_platform::{Cx, CxPassParent, DrawListId, UiSignal};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
};

#[derive(Debug)]
pub struct Rasterizer {
    renderer: Renderer,
    grayscale_atlas: GrayscaleAtlas,
    color_atlas: ColorAtlas,
    workers: Option<Workers>,
    draw_dpi: Option<f32>,
    lookahead: usize,
    new_glyph_count: usize,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DrawOwner {
    pub list: DrawListId,
    pub redraw_id: u64,
}

#[derive(Default)]
struct Repaints {
    owners: Vec<DrawOwner>,
    branches: HashSet<DrawListId>,
}

impl Repaints {
    fn apply(&mut self, cx: &mut Cx) {
        if self.owners.is_empty() { return; }
        for owner in self.owners.drain(..) {
            // A replay can move a retained subtree into another pass. Walk
            // the live ancestry, not the pass observed at submission time.
            let Some(list) = cx.draw_lists.checked_index(owner.list) else { continue };
            if list.redraw_id != owner.redraw_id || list.draw_items.len() == 0 { continue; }
            let mut next = Some(owner.list);
            while let Some(id) = next {
                if !self.branches.insert(id) { break; }
                let Some(list) = cx.draw_lists.checked_index(id) else { break };
                next = list.codeflow_parent_id;
                for (root, pass_id) in cx.draw_lists.captures_of(id) {
                    if cx.passes.checked_index(pass_id).is_some_and(|pass| {
                        pass.main_draw_list_id == Some(root) && matches!(pass.parent, CxPassParent::Pass(_))
                    }) && !cx.passes.is_dirty(pass_id) {
                        cx.passes.mark_dirty(Some(pass_id));
                    }
                }
                let Some(pass_id) = list.pass_id else { continue };
                let Some(pass) = cx.passes.checked_index(pass_id) else { continue };
                if pass.main_draw_list_id == Some(id) {
                    if !cx.passes.is_dirty(pass_id) { cx.repaint_pass(pass_id); }
                    break;
                }
            }
        }
        self.branches.clear();
    }
}

// Identity matches the atlas, including the selected strike rather than the
// requested display scale. Jobs contain no page handles or borrowed pixels.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Key {
    image: GlyphImageKey,
    strike: Option<u16>,
}

struct Spec {
    key: Key,
    origin: Point<f32>,
    scale: f32,
    outline: Option<GlyphOutline>,
}

#[derive(Clone)]
struct Source {
    face: Arc<FontFace>,
    em: u16,
}

struct Reservation {
    page: usize,
    bounds: Rect<usize>,
    source: Source,
    first: DrawOwner,
    others: Vec<DrawOwner>,
    submitted: u64,
}

impl Reservation {
    fn include(&mut self, owner: DrawOwner) {
        if self.first.list == owner.list {
            self.first = owner;
        } else if let Some(previous) = self.others.iter_mut().find(|entry| entry.list == owner.list) {
            *previous = owner;
        } else {
            self.others.push(owner);
        }
    }

    fn owners(&self) -> impl Iterator<Item = DrawOwner> + '_ {
        std::iter::once(self.first).chain(self.others.iter().copied())
    }
}

impl Rasterizer {
    pub fn new(settings: Settings) -> Self {
        Self {
            renderer: Renderer::new(settings.sdfer),
            grayscale_atlas: GrayscaleAtlas::new(settings.grayscale_atlas_size),
            color_atlas: ColorAtlas::new(settings.color_atlas_size),
            workers: None,
            draw_dpi: None,
            lookahead: 0,
            new_glyph_count: 0,
        }
    }

    pub fn sdfer(&self) -> &Sdfer {
        &self.renderer.sdfer
    }

    pub fn grayscale_atlas(&self) -> &GrayscaleAtlas {
        &self.grayscale_atlas
    }

    pub fn color_atlas(&self) -> &ColorAtlas {
        &self.color_atlas
    }

    pub fn grayscale_atlas_mut(&mut self) -> &mut GrayscaleAtlas {
        &mut self.grayscale_atlas
    }

    pub fn color_atlas_mut(&mut self) -> &mut ColorAtlas {
        &mut self.color_atlas
    }

    pub(crate) fn take_new_glyph_count(&mut self) -> usize {
        std::mem::take(&mut self.new_glyph_count)
    }

    pub(crate) fn begin_frame(&mut self) {
        self.prune_released();
        self.lookahead = 64;
    }

    pub(crate) fn set_draw_dpi(&mut self, dpi: Option<f32>) {
        self.draw_dpi = dpi.filter(|_| !cfg!(target_arch = "wasm32"));
    }

    fn workers(&mut self) -> &mut Workers {
        let settings = self.renderer.sdfer.settings();
        self.workers.get_or_insert_with(|| Workers::start(settings))
    }

    // Speculate only on a bounded prefix of newly shaped rows. A measurement
    // can be discarded, so do not allocate a slot or retain the layout here.
    pub(super) fn prepare_rows<'a>(&mut self, rows: impl Iterator<Item = &'a LaidoutRow>) {
        let Some(dpi) = self.draw_dpi else { return };
        if self.lookahead == 0 { return; }
        for row in rows {
            self.lookahead -= 1;
            if self.lookahead == 0 { return; }
            for glyph in &row.glyphs {
                if self.workers.as_ref().is_some_and(|workers| !workers.can_prefetch()) {
                    self.lookahead = 0;
                    return;
                }
                self.lookahead -= 1;
                if self.lookahead == 0 { return; }
                let scale = glyph.font_size_in_lpxs * dpi;
                let Some(spec) = self.spec(&glyph.font, glyph.id, scale) else { continue };
                if spec.key.bytes() > 256 * 256 || self.cached(&spec.key).is_some() { continue; }
                let workers = self.workers();
                if workers.can_prefetch() && workers.accepts(&spec.key) && !workers.running(&spec.key) {
                    let source = spec.source(&glyph.font, scale);
                    workers.submit(spec.key, source, spec.outline);
                }
            }
        }
    }

    pub fn rasterize_glyph(
        &mut self, font: &Font, glyph_id: GlyphId, dpxs_per_em: f32,
    ) -> Option<RasterizedGlyph> {
        self.resolve(font, glyph_id, dpxs_per_em, None, None)
    }

    pub(super) fn rasterize_for_draw(
        &mut self, font: &Font, glyph_id: GlyphId, dpxs_per_em: f32, owner: DrawOwner, draw: Option<&mut crate::CxDraw>,
    ) -> Option<RasterizedGlyph> {
        self.resolve(font, glyph_id, dpxs_per_em, self.draw_dpi.map(|_| owner), draw)
    }

    fn spec(&self, font: &Font, glyph_id: GlyphId, dpxs_per_em: f32) -> Option<Spec> {
        let mut outline = None;
        if let Some(bounds) = font.glyph_outline_bounds_in_ems(glyph_id, &mut outline) {
            let scale = if dpxs_per_em < 32.0 { 64.0 } else { 128.0 };
            let inner = glyph_outline_image_size(bounds.size, scale);
            let size = inner + Size::from(self.sdfer().settings().padding * 2);
            let max = self.grayscale_atlas.size();
            if inner.width != 0 && inner.height != 0 && size.width <= max.width && size.height <= max.height {
                return Some(Spec {
                    key: Key { image: GlyphImageKey { font_id: font.id(), glyph_id, size }, strike: None },
                    origin: bounds.origin * scale,
                    scale,
                    outline,
                });
            }
        }
        let metrics = font.raster_metrics(glyph_id, dpxs_per_em, &mut None)?;
        let size = metrics.size + Size::from(2 * COLOR_PADDING);
        let max = self.color_atlas.size();
        if metrics.pixels_per_em == 0 || size.width > max.width || size.height > max.height {
            return None;
        }
        Some(Spec {
            key: Key {
                image: GlyphImageKey { font_id: font.id(), glyph_id, size },
                strike: Some(metrics.pixels_per_em),
            },
            origin: metrics.origin_in_dpxs,
            scale: metrics.pixels_per_em as f32,
            outline: None,
        })
    }

    fn cached(&self, key: &Key) -> Option<(usize, Rect<usize>)> {
        match key.strike {
            Some(ppem) => self.color_atlas.cached_strike(&key.image, ppem),
            None => self.grayscale_atlas.cached_strike(&key.image, 0),
        }
    }

    fn resolve(
        &mut self, font: &Font, glyph_id: GlyphId, dpxs_per_em: f32, owner: Option<DrawOwner>,
        draw: Option<&mut crate::CxDraw>,
    ) -> Option<RasterizedGlyph> {
        let spec = self.spec(font, glyph_id, dpxs_per_em)?;
        self.prune_released();
        let key = &spec.key;
        let (page, bounds, fresh, atlas_kind, padding, atlas_size) = match key.strike {
            Some(strike) => {
                let (page, bounds, fresh) = self.color_atlas.reserve_strike(key.image.clone(), strike)?;
                (page, bounds, fresh, AtlasKind::Color, COLOR_PADDING, self.color_atlas.page_size(page)?)
            }
            None => {
                let (page, bounds, fresh) = self.grayscale_atlas.reserve_strike(key.image.clone(), 0)?;
                (page, bounds, fresh, AtlasKind::Grayscale, self.sdfer().settings().padding,
                    self.grayscale_atlas.page_size(page)?)
            }
        };
        let glyph = RasterizedGlyph {
            atlas_kind,
            atlas_page: page,
            atlas_size,
            atlas_image_bounds: bounds,
            atlas_image_padding: padding,
            origin_in_dpxs: spec.origin,
            dpxs_per_em: spec.scale,
        };
        if !fresh {
            let Some(workers) = &mut self.workers else { return Some(glyph) };
            if workers.pending.is_empty() { return Some(glyph); }
            let Some(reservation) = workers.pending.get_mut(key) else { return Some(glyph) };
            if let Some(owner) = owner {
                reservation.include(owner);
                return Some(glyph);
            }
        }
        let source = spec.source(font, dpxs_per_em);
        if let Some(owner) = owner {
            let workers = self.workers();
            if workers.limit != 0 {
                if !workers.running(key) {
                    if workers.waiting.is_empty() && workers.accepts(key) {
                        workers.submit(key.clone(), source.clone(), spec.outline);
                    } else {
                        // Only a live slot identity waits. No outline, layout,
                        // staging pixels or task is queued on overflow.
                        workers.waiting.push_back(key.clone());
                    }
                }
                workers.pending.insert(spec.key, Reservation {
                    page, bounds, source, first: owner, others: Vec::new(), submitted: owner.redraw_id,
                });
                return Some(glyph);
            }
        }
        // An explicit read (also offscreen, WASM or unavailable threads)
        // resolves just this glyph. Never drain unrelated draw reservations.
        let prepared = self.workers.as_mut().and_then(|workers| {
            if let Some(slot) = workers.pending.remove(key) {
                workers.waiting.retain(|waiting| waiting != key);
                workers.repaint.owners.extend(slot.owners());
            }
            workers.active.iter().find(|job| job.key == *key).cloned()
        });
        let fonts;
        let published = if let Some(draw) = draw {
            fonts = draw.fonts.borrow();
            Some((&*fonts, &mut *draw.cx))
        } else { None };
        if let Some(job) = prepared {
            self.write_pixels(page, bounds, job.result.wait(), !fresh, published);
        } else if key.strike.is_some() {
            let target = self.color_atlas.write_image(page, bounds, !fresh, || {
                published.map(|(fonts, cx)| fonts.color_pixels(cx, page))
            });
            self.renderer.decode_bitmap(key, &source, target.subimage_mut(Rect::from(bounds.size).unpad(COLOR_PADDING)));
            self.new_glyph_count += 1;
        } else {
            let pixels = self.renderer.render(key, &source, spec.outline.as_ref());
            self.write_pixels(page, bounds, &pixels, !fresh, published);
        }
        Some(glyph)
    }

    fn write_pixels(&mut self, page: usize, bounds: Rect<usize>, pixels: &Pixels, patch: bool,
        published: Option<(&Fonts, &mut Cx)>,
    ) {
        match pixels {
            Pixels::Outline(sdf) => {
                let mut target = self.grayscale_atlas.write_image(page, bounds, patch, || {
                    published.map(|(fonts, cx)| fonts.grayscale_pixels(cx, page))
                });
                Sdfer::write_sdf(sdf, &mut target);
            }
            Pixels::Bitmap(bitmap) => {
                let target = self.color_atlas.write_image(page, bounds, patch, || {
                    published.map(|(fonts, cx)| fonts.color_pixels(cx, page))
                });
                let mut inner = target.subimage_mut(Rect::from(bounds.size).unpad(COLOR_PADDING));
                for (y, row) in bitmap.as_pixels().chunks_exact(bitmap.size().width).enumerate() {
                    inner.row_mut(y).copy_from_slice(row);
                }
            }
        }
        self.new_glyph_count += 1;
    }

    fn prune_released(&mut self) {
        let Some(workers) = &mut self.workers else { return };
        let epochs = (self.grayscale_atlas.release_epoch(), self.color_atlas.release_epoch());
        if workers.epochs == epochs { return; }
        workers.epochs = epochs;
        workers.pending.retain(|key, slot| {
            let cached = match key.strike {
                Some(ppem) => self.color_atlas.cached_strike(&key.image, ppem),
                None => self.grayscale_atlas.cached_strike(&key.image, 0),
            };
            cached == Some((slot.page, slot.bounds))
        });
        workers.waiting.retain(|key| workers.pending.contains_key(key));
    }

    pub(crate) fn has_ready(&mut self) -> bool {
        let Some(workers) = &mut self.workers else { return false };
        if workers.pending.is_empty() {
            // A measurement that was never drawn must not pin its face or
            // staging pixels until another unrelated window happens to draw.
            workers.active.retain(|job| job.result.get().is_none());
            return !workers.repaint.owners.is_empty();
        }
        workers.active.iter().any(|job| job.result.get().is_some())
    }

    // One bounded batch per draw or completion wake. No join, receive,
    // synchronous work stealing or polling for the next batch.
    pub(crate) fn commit_ready(&mut self, cx: &mut Cx, in_draw: bool, fonts: Option<&Fonts>) {
        self.prune_released();
        let Some(mut workers) = self.workers.take() else { return };
        workers.active.retain(|job| {
            let Some(pixels) = job.result.get() else { return true };
            let Some(slot) = workers.pending.remove(&job.key) else { return false };
            if self.cached(&job.key) != Some((slot.page, slot.bounds)) { return false; }
            let patch = !in_draw || slot.submitted != cx.redraw_id;
            self.write_pixels(slot.page, slot.bounds, pixels, patch, fonts.map(|fonts| (fonts, &mut *cx)));
            if patch { workers.repaint.owners.extend(slot.owners()); }
            false
        });
        workers.refill();
        workers.repaint.apply(cx);
        if workers.pending.is_empty() && workers.pending.capacity() > 1024 {
            workers.pending = HashMap::new();
            workers.waiting = VecDeque::new();
        }
        self.workers = Some(workers);
    }
}

impl Spec {
    fn source(&self, font: &Font, requested: f32) -> Source {
        Source {
            face: font.face().clone(),
            em: (if self.key.strike.is_some() { requested } else { self.scale }) as u16,
        }
    }
}

enum Pixels {
    Outline(Image2d<Unorm8>),
    Bitmap(Image<Bgra>),
}

#[derive(Debug)]
struct Renderer {
    sdfer: Sdfer,
    png_buffer: Vec<u8>,
}

impl Renderer {
    fn new(settings: sdfer::Settings) -> Self {
        Self { sdfer: Sdfer::new(settings), png_buffer: Vec::new() }
    }

    fn decode_bitmap(&mut self, key: &Key, source: &Source, mut output: super::image::SubimageMut<'_, Bgra>) {
        let image = source.face.glyph_raster_image(key.image.glyph_id, source.em).unwrap();
        image.decode_with_buffer(&mut output, &mut self.png_buffer);
        if self.png_buffer.capacity() > 256 * 256 * 4 { self.png_buffer = Vec::new(); }
    }

    fn render(&mut self, key: &Key, source: &Source, outline: Option<&GlyphOutline>) -> Pixels {
        let glyph = key.image.glyph_id;
        let size = key.image.size;
        if key.strike.is_some() {
            let inner = size - Size::from(2 * COLOR_PADDING);
            let mut bitmap = Image::new(inner);
            self.decode_bitmap(key, source, bitmap.subimage_mut(inner.into()));
            Pixels::Bitmap(bitmap)
        } else {
            let parsed;
            let outline = match outline {
                Some(outline) => outline,
                None => {
                    parsed = source.face.glyph_outline(glyph).unwrap();
                    &parsed
                }
            };
            let size = size - Size::from(self.sdfer.settings().padding * 2);
            let pixels = self.sdfer.outline_to_sdf(outline, source.em as f32, size);
            if size.width > 256 || size.height > 256 { self.sdfer = Sdfer::new(self.sdfer.settings()); }
            Pixels::Outline(pixels)
        }
    }
}

struct Job {
    key: Key,
    source: Source,
    outline: Option<GlyphOutline>,
    result: OnceLock<Pixels>,
}

struct Workers {
    sender: mpsc::SyncSender<Arc<Job>>,
    busy: Arc<AtomicUsize>,
    active: Vec<Arc<Job>>,
    limit: usize,
    // One compact record per nonresident atlas entry. Only the drawing
    // thread sees locations; released pages invalidate these before refill.
    pending: HashMap<Key, Reservation>,
    waiting: VecDeque<Key>,
    newest: bool,
    epochs: (u64, u64),
    repaint: Repaints,
}

impl Workers {
    fn start(settings: sdfer::Settings) -> Self {
        const JOBS_PER_WORKER: usize = 4;
        let count = std::thread::available_parallelism()
            .map_or(1, |n| n.get().saturating_sub(1).clamp(1, 3));
        let (sender, receiver) = mpsc::sync_channel::<Arc<Job>>(count * JOBS_PER_WORKER);
        let receiver = Arc::new(Mutex::new(receiver));
        let busy = Arc::new(AtomicUsize::new(0));
        let mut limit = 0;
        for _ in 0..count {
            let receiver = receiver.clone();
            let busy = busy.clone();
            let thread = std::thread::Builder::new().name("makepad-glyph".into()).spawn(move || {
                let mut renderer = Renderer::new(settings);
                loop {
                    let queued = receiver.lock().unwrap().recv();
                    let Ok(job) = queued else { break };
                    let pixels = renderer.render(&job.key, &job.source, job.outline.as_ref());
                    let _ = job.result.set(pixels);
                    // Coalesce bursts. The last producer publishes progress
                    // even when the UI has stopped drawing entirely.
                    if busy.fetch_sub(1, Ordering::AcqRel) == 1 {
                        UiSignal::GLYPHS.raise();
                    }
                }
            });
            if thread.is_err() { break; }
            limit += JOBS_PER_WORKER;
        }
        Self {
            sender, busy, active: Vec::with_capacity(limit), limit,
            pending: HashMap::new(), waiting: VecDeque::new(), newest: false,
            epochs: (0, 0), repaint: Repaints::default(),
        }
    }

    fn can_prefetch(&self) -> bool {
        self.active.len() < self.limit / 2 && self.waiting.is_empty()
    }

    fn running(&self, key: &Key) -> bool {
        self.active.iter().any(|job| job.key == *key)
    }

    fn accepts(&self, key: &Key) -> bool {
        // One exceptional glyph may run alone. Normal work has both a slot
        // limit and a byte limit including results waiting for publication.
        self.active.len() < self.limit && (self.active.is_empty() ||
            self.active.iter().map(|job| job.key.bytes()).sum::<usize>() + key.bytes() <= 1024 * 1024)
    }

    fn submit(&mut self, key: Key, source: Source, outline: Option<GlyphOutline>) {
        let job = Arc::new(Job {
            key, source, outline: outline.filter(|outline| outline.command_count() <= 4096),
            result: OnceLock::new(),
        });
        self.busy.fetch_add(1, Ordering::Relaxed);
        // Active includes everything still in the channel, running, or
        // produced but not committed. Admission already reserved this slot.
        assert!(self.sender.try_send(job.clone()).is_ok(), "admitted glyph has a worker slot");
        self.active.push(job);
    }

    fn refill(&mut self) {
        // Newly exposed text need not wait behind a whole previous viewport;
        // always make progress on old reservations too.
        while let Some(key) = if self.newest { self.waiting.back() } else { self.waiting.front() } {
            if !self.accepts(key) { break; }
            let key = if self.newest { self.waiting.pop_back() } else { self.waiting.pop_front() }.unwrap();
            self.newest = !self.newest;
            let source = self.pending[&key].source.clone();
            self.submit(key, source, None);
        }
    }
}

impl Key {
    fn bytes(&self) -> usize {
        self.image.size.width * self.image.size.height * if self.strike.is_some() { 4 } else { 1 }
    }
}

impl std::fmt::Debug for Workers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workers").field("pending", &self.pending.len()).finish()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub sdfer: sdfer::Settings,
    pub grayscale_atlas_size: Size<usize>,
    pub color_atlas_size: Size<usize>,
}

#[derive(Clone, Copy, Debug)]
pub struct RasterizedGlyph {
    pub atlas_kind: AtlasKind,
    pub atlas_page: usize,
    pub atlas_size: Size<usize>,
    pub atlas_image_bounds: Rect<usize>,
    pub atlas_image_padding: usize,
    pub origin_in_dpxs: Point<f32>,
    pub dpxs_per_em: f32,
}

#[derive(Clone, Copy, Debug)]
pub enum AtlasKind {
    Grayscale,
    Color,
}

fn glyph_outline_image_size(size_in_ems: Size<f32>, dpxs_per_em: f32) -> Size<usize> {
    let size_in_dpxs = size_in_ems * dpxs_per_em;
    Size::new(
        size_in_dpxs.width.ceil() as usize,
        size_in_dpxs.height.ceil() as usize,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{
        font::FontId,
        font_face::FontFace,
        image::{Bgra, Image},
        num::Zero,
    };
    use std::{cell::RefCell, rc::Rc};
    use makepad_platform::{DrawList, LiveNew, Pass};

    fn draw_owner(cx: &mut Cx) -> (DrawList, DrawOwner) {
        let list = DrawList::new(cx);
        let owner = DrawOwner { list: list.id(), redraw_id: cx.redraw_id };
        (list, owner)
    }

    // Only tests force completion. Wait outside commit_ready so even a
    // single-core test machine observes exactly the same batches.
    fn finish(rasterizer: &mut Rasterizer, cx: &mut Cx) {
        while let Some(workers) = &rasterizer.workers {
            if workers.active.is_empty() {
                assert!(workers.pending.is_empty());
                break;
            }
            for job in &workers.active { job.result.wait(); }
            rasterizer.commit_ready(cx, false, None);
        }
    }

    fn fixture(data: Vec<u8>) -> (Font, Rc<RefCell<Rasterizer>>) {
        let settings = Settings {
            sdfer: sdfer::Settings { padding: 4, radius: 8.0, cutoff: 0.25 },
            grayscale_atlas_size: Size::new(160, 160),
            color_atlas_size: Size::new(6, 5),
        };
        let rasterizer = Rc::new(RefCell::new(Rasterizer::new(settings)));
        let face = FontFace::from_data_and_index(Arc::new(data), 0).unwrap();
        let font = Font::new(FontId::from(1), rasterizer.clone(), face, 0.0, 0.0);
        (font, rasterizer)
    }

    #[test]
    fn demanded_sdfs_match_fresh_coverage_across_sizes_hits_and_recycling() {
        let (font, rasterizer) = fixture(include_bytes!("../../../makepad-widgets/resources/NotoSans-Regular.ttf").to_vec());
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (_list, owner) = draw_owner(&mut cx);
        rasterizer.borrow_mut().set_draw_dpi(Some(1.0));
        let mut drawn = Vec::new();
        for (ch, size) in [('A', 12.0), ('j', 36.0), ('/', 14.0), ('O', 36.0), ('A', 32.0), ('i', 12.0)] {
            let id = font.ttf_parser_face().glyph_index(ch).unwrap().0;
            let glyph = rasterizer.borrow_mut().rasterize_for_draw(&font, id, size, owner, None).unwrap();
            let hit = rasterizer.borrow_mut().rasterize_for_draw(&font, id, size, owner, None).unwrap();
            assert_eq!(hit.atlas_page, glyph.atlas_page);
            assert_eq!(hit.atlas_image_bounds, glyph.atlas_image_bounds);
            drawn.push((id, size, glyph));
        }
        let mut rasterizer = rasterizer.borrow_mut();
        finish(&mut rasterizer, &mut cx);
        assert_eq!(rasterizer.take_new_glyph_count(), drawn.len());
        assert_eq!(rasterizer.take_new_glyph_count(), 0);
        for &(id, _, glyph) in &drawn {
            let outline = font.glyph_outline(id).unwrap();
            let size = glyph_outline_image_size(outline.size_in_ems(), glyph.dpxs_per_em);
            let mut coverage = Image::new(size);
            outline.rasterize(glyph.dpxs_per_em, &mut coverage.subimage_mut(size.into()));
            let mut expected = Image::new(glyph.atlas_image_bounds.size);
            Sdfer::new(rasterizer.sdfer().settings()).coverage_to_sdf(
                &coverage.subimage(size.into()),
                &mut expected.subimage_mut(glyph.atlas_image_bounds.size.into()),
            );
            let page = rasterizer.grayscale_atlas().image(glyph.atlas_page);
            assert_eq!(page.subimage(glyph.atlas_image_bounds).to_image(), expected);
        }
        let &(id, size, old) = drawn.iter().find(|(_, _, glyph)| glyph.atlas_page != 0).unwrap();
        let expected = rasterizer.grayscale_atlas().image(old.atlas_page).subimage(old.atlas_image_bounds).to_image();
        rasterizer.grayscale_atlas_mut().release_page(old.atlas_page);
        let new = rasterizer.rasterize_for_draw(&font, id, size, owner, None).unwrap();
        // Synchronous users must see complete pixels even before texture preparation.
        let hit = rasterizer.rasterize_glyph(&font, id, size).unwrap();
        assert_eq!(hit.atlas_page, new.atlas_page);
        assert_eq!(hit.atlas_image_bounds, new.atlas_image_bounds);
        assert_eq!(rasterizer.take_new_glyph_count(), 1);
        assert_eq!(rasterizer.grayscale_atlas().image(hit.atlas_page).subimage(hit.atlas_image_bounds).to_image(), expected);
    }

    #[test]
    fn korean_burst_matches_synchronous_pixels_across_pages_and_interleaved_reads() {
        let (font, rasterizer) = fixture(
            include_bytes!("../../../../../gui/resources/fonts/NotoSansKR-Regular.otf").to_vec(),
        );
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (_list, owner) = draw_owner(&mut cx);
        let mut queued = rasterizer.borrow_mut();
        queued.set_draw_dpi(Some(1.0));
        let mut reference = Rasterizer::new(Settings {
            sdfer: queued.sdfer().settings(),
            grayscale_atlas_size: queued.grayscale_atlas.size(),
            color_atlas_size: queued.color_atlas.size(),
        });
        let mut drawn = Vec::new();
        for (i, ch) in "가나다라마바사아자차카타파하한글입력창테스트한글".chars().enumerate() {
            let id = font.ttf_parser_face().glyph_index(ch).unwrap().0;
            let size = if i % 3 == 0 { 36.0 } else { 16.0 };
            let glyph = queued.rasterize_for_draw(&font, id, size, owner, None).unwrap();
            drawn.push((id, size, glyph));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let workers = queued.workers.as_ref().unwrap();
            assert_eq!(workers.active.len(), workers.limit);
            assert!(!workers.waiting.is_empty());
            assert_eq!(queued.take_new_glyph_count(), 0, "overflow must not spill onto the caller");
        }
        let (id, size, first) = drawn[0];
        let hit = queued.rasterize_glyph(&font, id, size).unwrap();
        assert_eq!(hit.atlas_image_bounds, first.atlas_image_bounds);
        assert!(queued.grayscale_atlas.image(hit.atlas_page).subimage(hit.atlas_image_bounds)
            .to_image().as_pixels().iter().any(|pixel| pixel.r() != 0));
        finish(&mut queued, &mut cx);
        assert!(queued.grayscale_atlas.page_count() > 1);
        for (id, size, glyph) in drawn {
            let expected = reference.rasterize_glyph(&font, id, size).unwrap();
            assert_eq!(glyph.atlas_size, queued.grayscale_atlas.image(glyph.atlas_page).size());
            assert_eq!(
                queued.grayscale_atlas.image(glyph.atlas_page).subimage(glyph.atlas_image_bounds).to_image(),
                reference.grayscale_atlas.image(expected.atlas_page).subimage(expected.atlas_image_bounds).to_image(),
            );
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn window_layout_prepares_without_allocating_and_publishes_to_retained_captures() {
        use crate::{
            cx_draw::publish_glyphs, dvec2, Align, Cx2d, CxDraw, DrawEvent, DrawList2d, DrawListExt,
            DrawText, Layout, TextureFormat, WindowHandle,
            text::loader::{FontDefinition, FontFamilyDefinition},
        };

        let mut cx = Cx::new(Box::new(|_, _| {}));
        crate::live_design(&mut cx);
        DrawText::register_main_module(&mut cx);
        cx.live_expand();
        let mut text = DrawText::new_local(&mut cx);
        text.text_style.font_size = 12.0;
        let window = WindowHandle::new(&mut cx);
        let pass = Pass::new(&mut cx);
        window.set_pass(&mut cx, &pass);
        let capture = Pass::new(&mut cx);
        let unrelated = Pass::new(&mut cx);
        let mut list = DrawList2d::new(&mut cx);
        let mut snapshot = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let fonts = draw.fonts.clone();
        let rasterizer = fonts.borrow().rasterizer().clone();
        let id = FontId::from(11);
        fonts.borrow_mut().define_font(id, FontDefinition {
            data: Arc::new(include_bytes!("../../../makepad-widgets/resources/NotoSans-Regular.ttf").to_vec()),
            index: 0, variations: Vec::new(), ascender_fudge_in_ems: 0.0, descender_fudge_in_ems: 0.0,
        });
        fonts.borrow_mut().redefine_font_family(
            text.text_style.font_family.font_family_id(), FontFamilyDefinition { font_ids: vec![id] },
        );
        draw.begin_pass(&pass, Some(1.0));
        list.begin_always(&mut draw);
        let layout = text.layout(&mut draw, 0.0, 0.0, None, false, Align::default(), "ABCDEFGHIJKLMNOPQRSTUVWXYZ");
        {
            let r = rasterizer.borrow();
            assert_eq!(r.grayscale_atlas.page_count(), 0);
            assert!(!r.workers.as_ref().unwrap().active.is_empty());
        }
        {
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_sized_turtle(dvec2(720.0, 100.0), Layout::default());
            text.draw_abs_laidout(&mut cx, dvec2(0.0, 0.0), &layout);
            cx.end_pass_sized_turtle();
        }
        list.end(&mut draw);
        draw.make_child_pass(&capture);
        draw.begin_pass(&capture, Some(1.0));
        snapshot.begin_always(&mut draw);
        draw.append_sub_draw_list(&list);
        snapshot.end(&mut draw);
        draw.end_pass(&capture);
        draw.end_pass(&pass);
        drop(draw);

        // More than one batch, regardless of worker timing. No widget draws
        // again: even the captured copy must observe the new texels.
        let texture = fonts.borrow_mut().grayscale_texture(&mut cx, 0).clone();
        let old_paint = cx.draw_lists[list.id()].redraw_id;
        cx.passes.clear_dirty(pass.pass_id());
        cx.passes.clear_dirty(capture.pass_id());
        cx.passes.clear_dirty(unrelated.pass_id());
        let ink = |cx: &Cx| {
            let TextureFormat::VecRu8 { data: Some(pixels), .. } = texture.get_format(cx) else { panic!() };
            pixels.iter().filter(|&&pixel| pixel != 0).count()
        };
        let before = ink(&cx);
        for _ in 0..layout.rows[0].glyphs.len() {
            {
                let r = rasterizer.borrow();
                let workers = r.workers.as_ref().unwrap();
                if workers.pending.is_empty() { break; }
                assert!(!workers.active.is_empty());
                for job in &workers.active { job.result.wait(); }
            }
            publish_glyphs(&mut cx);
        }
        assert!(rasterizer.borrow().workers.as_ref().unwrap().pending.is_empty());
        assert!(ink(&cx) > before);
        assert_eq!(cx.draw_lists[list.id()].redraw_id, old_paint);
        assert!(cx.passes.is_dirty(pass.pass_id()));
        assert!(cx.passes.is_dirty(capture.pass_id()));
        assert!(!cx.passes.is_dirty(unrelated.pass_id()));
        cx.passes.clear_dirty(pass.pass_id());
        publish_glyphs(&mut cx);
        assert!(!cx.passes.is_dirty(pass.pass_id()));

        // A recycled draw-list slot drops the only reader even when no
        // widget runs DrawText again. The captured sub-list is not a reader.
        drop(texture);
        fonts.borrow_mut().retire_atlas_pages();
        assert!(rasterizer.borrow().grayscale_atlas.has_page(0));
        drop(list);
        let _replacement = DrawList2d::new(&mut cx);
        let _draw = CxDraw::new(&mut cx, &event);
        assert!(!rasterizer.borrow().grayscale_atlas.has_page(0));
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn retired_strike_cannot_patch_its_reused_slot_or_wake_a_replaced_list() {
        let (font, rasterizer) = fixture(bitmap_font());
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (list, owner) = draw_owner(&mut cx);
        let pass = Pass::new(&mut cx);
        let child = DrawList::new(&mut cx);
        cx.passes[pass.pass_id()].main_draw_list_id = Some(list.id());
        cx.draw_lists[list.id()].pass_id = Some(pass.pass_id());
        let mut r = rasterizer.borrow_mut();
        r.set_draw_dpi(Some(1.0));
        let old = r.rasterize_for_draw(&font, 0, 12.0, owner, None).unwrap();
        assert_eq!(r.take_new_glyph_count(), 0);
        r.color_atlas_mut().release_page(old.atlas_page);
        let new = r.rasterize_for_draw(&font, 0, 24.0, owner, None).unwrap();
        assert_eq!(old.atlas_page, new.atlas_page);
        assert_eq!(old.atlas_image_bounds, new.atlas_image_bounds);
        cx.draw_lists[list.id()].clear_draw_items(owner.redraw_id + 1);
        cx.draw_lists[list.id()].append_sub_list(owner.redraw_id + 1, child.id());
        cx.passes.clear_dirty(pass.pass_id());
        finish(&mut r, &mut cx);
        assert_eq!(r.take_new_glyph_count(), 1);
        assert_eq!(r.color_atlas.image(new.atlas_page)[Point::new(2, 2)], Bgra::new(0, 255, 0, 255));
        assert!(!cx.passes.is_dirty(pass.pass_id()));
    }

    // One bitmap-only glyph with three equal-sized PNG strikes. The middle
    // one extends furthest to the right. The font understates the PNG width.
    fn bitmap_font() -> Vec<u8> {
        let mut cbdt = vec![0, 3, 0, 0];
        let mut cblc = vec![0; 8 + 3 * 48];
        cblc[..8].copy_from_slice(&[0, 3, 0, 0, 0, 0, 0, 3]);
        for (i, (ppem, x, index)) in [(16, 1, 0), (24, 9, 1), (32, 3, 0)].into_iter().enumerate() {
            let mut png = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut png, 2, 1);
                encoder.set_color(png::ColorType::Indexed);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.set_palette(vec![255, 0, 0, 0, 255, 0]);
                encoder.write_header().unwrap().write_image_data(&[index, 1 - index]).unwrap();
            }
            let offset = cblc.len() as u32;
            let record = &mut cblc[8 + i * 48..][..48];
            record[..4].copy_from_slice(&offset.to_be_bytes());
            record[4..8].copy_from_slice(&24u32.to_be_bytes());
            record[8..12].copy_from_slice(&1u32.to_be_bytes());
            record[44..].copy_from_slice(&[ppem, ppem, 32, 1]);
            // One index subtable, format 1, pointing at a format 17 image.
            cblc.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 8, 0, 1, 0, 17]);
            cblc.extend_from_slice(&(cbdt.len() as u32).to_be_bytes());
            cblc.extend_from_slice(&0u32.to_be_bytes());
            cblc.extend_from_slice(&(9 + png.len() as u32).to_be_bytes());
            cbdt.extend_from_slice(&[1, 1, x, 0, 2]);
            cbdt.extend_from_slice(&(png.len() as u32).to_be_bytes());
            cbdt.extend_from_slice(&png);
        }
        let mut head = vec![0; 54];
        head[18..20].copy_from_slice(&1000u16.to_be_bytes());
        let tables = [
            (b"CBDT", cbdt), (b"CBLC", cblc), (b"head", head),
            (b"hhea", vec![0; 36]), (b"maxp", vec![0, 0, 0x50, 0, 0, 1]),
        ];
        let mut data = vec![0; 12 + tables.len() * 16];
        data[..6].copy_from_slice(&[0, 1, 0, 0, 0, tables.len() as u8]);
        for (i, (tag, bytes)) in tables.into_iter().enumerate() {
            let offset = data.len() as u32;
            let record = &mut data[12 + i * 16..][..16];
            record[..4].copy_from_slice(tag);
            record[8..12].copy_from_slice(&offset.to_be_bytes());
            record[12..].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
            data.extend_from_slice(&bytes);
        }
        data
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn bad_bitmap_does_not_block_other_strikes_or_outline_jobs() {
        let mut bytes = bitmap_font();
        let idat = bytes.windows(4).position(|chunk| chunk == b"IDAT").unwrap();
        bytes[idat + 4] ^= 0xff;
        let (bitmap, rasterizer) = fixture(bytes);
        let face = FontFace::from_data_and_index(
            Arc::new(include_bytes!("../../../makepad-widgets/resources/NotoSans-Regular.ttf").to_vec()), 0,
        ).unwrap();
        let sans = Font::new(FontId::from(2), rasterizer.clone(), face, 0.0, 0.0);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (_list, owner) = draw_owner(&mut cx);
        let mut r = rasterizer.borrow_mut();
        r.set_draw_dpi(Some(1.0));
        let bad = r.rasterize_for_draw(&bitmap, 0, 16.0, owner, None).unwrap();
        let good = r.rasterize_for_draw(&bitmap, 0, 24.0, owner, None).unwrap();
        let id = sans.ttf_parser_face().glyph_index('A').unwrap().0;
        let letter = r.rasterize_for_draw(&sans, id, 16.0, owner, None).unwrap();
        finish(&mut r, &mut cx);
        assert_eq!(r.color_atlas.image(bad.atlas_page)[Point::new(2, 2)], Bgra::default());
        assert_eq!(r.color_atlas.image(good.atlas_page)[Point::new(2, 2)], Bgra::new(0, 255, 0, 255));
        assert!(r.grayscale_atlas.image(letter.atlas_page).as_pixels().iter().any(|p| p.r() != 0));
    }

    #[test]
    fn color_strikes_keep_padded_bounds_and_pixels_on_hit_and_reuse() {
        let (font, rasterizer) = fixture(bitmap_font());
        let paint = font.paint_bounds_in_ems(0);
        assert!(paint.max().x >= 13.0 / 24.0 - f32::EPSILON);
        let mut rasterizer = rasterizer.borrow_mut();
        let first = rasterizer.rasterize_glyph(&font, 0, 12.0).unwrap();
        let hit = rasterizer.rasterize_glyph(&font, 0, 16.0).unwrap();
        assert_eq!(first.atlas_image_bounds, Rect::from(Size::new(6, 5)));
        assert_eq!(first.atlas_image_bounds, hit.atlas_image_bounds);
        assert_eq!(first.atlas_page, hit.atlas_page);
        assert_eq!(first.origin_in_dpxs, Point::new(1.0, -1.0));
        assert_eq!(first.origin_in_dpxs, hit.origin_in_dpxs);
        assert_eq!(first.atlas_image_padding, 2);
        assert_eq!(rasterizer.take_new_glyph_count(), 1);
        let other = rasterizer.rasterize_glyph(&font, 0, 17.0).unwrap();
        assert_eq!(other.origin_in_dpxs, Point::new(9.0, -1.0));
        assert_eq!(other.dpxs_per_em, 24.0);
        assert_ne!(first.atlas_page, other.atlas_page);
        let pixel = Point::new(2, 2);
        let red = Bgra::new(0, 0, 255, 255);
        let green = Bgra::new(0, 255, 0, 255);
        assert_eq!(rasterizer.color_atlas().image(first.atlas_page)[pixel], red);
        assert_eq!(rasterizer.color_atlas().image(other.atlas_page)[pixel], green);
        assert_eq!(rasterizer.color_atlas().image(other.atlas_page)[Point::ZERO], Bgra::default());
        rasterizer.color_atlas_mut().release_page(other.atlas_page);
        let recycled = rasterizer.rasterize_glyph(&font, 0, 24.0).unwrap();
        assert_eq!(recycled.atlas_page, other.atlas_page);
        assert_eq!(recycled.atlas_image_bounds, other.atlas_image_bounds);
        assert_eq!(rasterizer.color_atlas().image(recycled.atlas_page)[pixel], green);
        assert_eq!(rasterizer.take_new_glyph_count(), 2);
    }
}

/*
use {
    crate::{
        font_atlas::CxFontAtlas,
        font_loader::{FontId, FontLoader},
        sdf_glyph_rasterizer::SdfGlyphRasterizer,
        svg_glyph_rasterizer::SvgGlyphRasterizer,
    },
    makepad_platform::*,
    std::{
        collections::HashMap,
        fs::{File, OpenOptions},
        io::{self, Read, Write},
        path::Path,
    },
};

#[derive(Debug)]
pub struct GlyphRasterizer {
    sdf_glyph_rasterizer: SdfGlyphRasterizer,
    svg_glyph_rasterizer: SvgGlyphRasterizer,
    cache: Cache,
}

impl GlyphRasterizer {
    pub fn new(cache_dir: Option<&Path>) -> Self {
        Self {
            sdf_glyph_rasterizer: SdfGlyphRasterizer::new(),
            svg_glyph_rasterizer: SvgGlyphRasterizer::new(),
            cache: Cache::new(cache_dir).expect("failed to load glyph raster cache"),
        }
    }

    pub fn get_or_rasterize_glyph(
        &mut self,
        font_loader: &mut FontLoader,
        font_atlas: &mut CxFontAtlas,
        Command {
            mode,
            params:
                params @ Params {
                    font_id,
                    atlas_page_id,
                    glyph_id,
                },
            ..
        }: Command,
    ) -> RasterizedGlyph<'_> {
        let font = font_loader[font_id].as_mut().unwrap();
        let atlas_page = &font.atlas_pages[atlas_page_id];
        let font_size = atlas_page.font_size_in_device_pixels;
        let font_path = font_loader.path(font_id).unwrap();
        let key = CacheKey::new(&font_path, glyph_id, font_size);
        if !self.cache.contains_key(&key) {
            self.cache
                .insert_with(key, |output| match mode {
                    Mode::Sdf => self.sdf_glyph_rasterizer.rasterize_sdf_glyph(
                        font_loader,
                        font_atlas,
                        params,
                        output,
                    ),
                    Mode::Svg => self.svg_glyph_rasterizer.rasterize_svg_glyph(
                        font_loader,
                        font_atlas,
                        params,
                        output,
                    ),
                })
                .expect("failed to update glyph raster cache")
        }
        self.cache.get(key).unwrap()
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Command {
    pub mode: Mode,
    pub params: Params,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Mode {
    Svg,
    Sdf,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Params {
    pub font_id: FontId,
    pub atlas_page_id: usize,
    pub glyph_id: usize,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RasterizedGlyph<'a> {
    pub size: SizeUsize,
    pub bytes: &'a [u8],
}

#[derive(Debug)]
struct Cache {
    data: Vec<u8>,
    data_file: Option<File>,
    index: HashMap<CacheKey, CacheIndexEntry>,
    index_file: Option<File>,
}

impl Cache {
    fn new(dir: Option<&Path>) -> io::Result<Self> {
        let mut data_file = match dir {
            Some(dir) => Some(
                OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .open(dir.join("glyph_raster_data"))?,
            ),
            None => None,
        };

        let mut data = Vec::new();
        if let Some(data_file) = &mut data_file {
            data_file.read_to_end(&mut data)?;
        }

        let mut index_file = match dir {
            Some(dir) => Some(
                OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .open(dir.join("glyph_raster_index"))?,
            ),
            None => None,
        };

        let mut index = HashMap::new();
        if let Some(index_file) = &mut index_file {
            loop {
                let mut buffer = [0; 32];
                match index_file.read_exact(&mut buffer) {
                    Ok(_) => (),
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
                    Err(error) => return Err(error),
                }
                index.insert(
                    CacheKey::from_bytes(buffer[0..8].try_into().unwrap()),
                    CacheIndexEntry::from_bytes(buffer[8..32].try_into().unwrap()),
                );
            }
        }
        Ok(Self {
            data,
            data_file,
            index,
            index_file,
        })
    }

    fn contains_key(&self, key: &CacheKey) -> bool {
        self.index.contains_key(key)
    }

    fn get(&self, key: CacheKey) -> Option<RasterizedGlyph<'_>> {
        let CacheIndexEntry { size, offset, len } = self.index.get(&key).copied()?;
        Some(RasterizedGlyph {
            size,
            bytes: &self.data[offset..][..len],
        })
    }

    fn insert_with(
        &mut self,
        key: CacheKey,
        f: impl FnOnce(&mut Vec<u8>) -> SizeUsize,
    ) -> io::Result<()> {
        let offset = self.data.len();
        let size = f(&mut self.data);
        let len = self.data.len() - offset;
        if let Some(data_file) = &mut self.data_file {
            data_file.write_all(&self.data[offset..][..len])?;
        }
        let index_entry = CacheIndexEntry { size, offset, len };
        self.index.insert(key, index_entry);
        if let Some(index_file) = &mut self.index_file {
            let mut buffer = [0; 32];
            buffer[0..8].copy_from_slice(&key.to_bytes());
            buffer[8..32].copy_from_slice(&index_entry.to_bytes());
            index_file.write_all(&buffer)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct CacheKey(LiveId);

impl CacheKey {
    fn new(font_path: &str, glyph_id: usize, font_size: f64) -> Self {
        Self(
            LiveId::empty()
                .bytes_append(font_path.as_bytes())
                .bytes_append(&glyph_id.to_ne_bytes())
                .bytes_append(&font_size.to_ne_bytes()),
        )
    }

    fn from_bytes(bytes: [u8; 8]) -> Self {
        Self(LiveId(u64::from_be_bytes(bytes)))
    }

    fn to_bytes(self) -> [u8; 8] {
        self.0 .0.to_be_bytes()
    }
}

#[derive(Clone, Copy, Debug)]
struct CacheIndexEntry {
    size: SizeUsize,
    offset: usize,
    len: usize,
}

impl CacheIndexEntry {
    fn from_bytes(bytes: [u8; 24]) -> Self {
        Self {
            size: SizeUsize {
                width: u32::from_be_bytes(bytes[0..4].try_into().unwrap())
                    .try_into()
                    .unwrap(),
                height: u32::from_be_bytes(bytes[4..8].try_into().unwrap())
                    .try_into()
                    .unwrap(),
            },
            offset: u64::from_be_bytes(bytes[8..16].try_into().unwrap())
                .try_into()
                .unwrap(),
            len: u64::from_be_bytes(bytes[16..24].try_into().unwrap())
                .try_into()
                .unwrap(),
        }
    }

    fn to_bytes(self) -> [u8; 24] {
        let mut bytes = [0; 24];
        bytes[0..4].copy_from_slice(&u32::try_from(self.size.width).unwrap().to_be_bytes());
        bytes[4..8].copy_from_slice(&u32::try_from(self.size.height).unwrap().to_be_bytes());
        bytes[8..16].copy_from_slice(&u64::try_from(self.offset).unwrap().to_be_bytes());
        bytes[16..24].copy_from_slice(&u64::try_from(self.len).unwrap().to_be_bytes());
        bytes
    }
}
*/
