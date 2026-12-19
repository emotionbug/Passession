use super::{
    font::{Font, GlyphId},
    font_atlas::{ColorAtlas, GlyphImage, GlyphImageKey, GrayscaleAtlas},
    geom::{Point, Rect, Size},
    glyph_outline::GlyphOutline,
    glyph_raster_image::COLOR_PADDING,
    sdfer,
    sdfer::Sdfer,
};
use ::sdfer::{Image2d, Unorm8};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex, OnceLock, Weak,
};

#[derive(Debug)]
pub struct Rasterizer {
    sdfer: Sdfer,
    grayscale_atlas: GrayscaleAtlas,
    color_atlas: ColorAtlas,
    png_buffer: Vec<u8>,
    workers: Option<SdfWorkers>,
    new_glyph_count: usize,
}

impl Rasterizer {
    pub fn new(settings: Settings) -> Self {
        Self {
            sdfer: Sdfer::new(settings.sdfer),
            grayscale_atlas: GrayscaleAtlas::new(settings.grayscale_atlas_size),
            color_atlas: ColorAtlas::new(settings.color_atlas_size),
            png_buffer: Vec::new(),
            workers: None,
            new_glyph_count: 0,
        }
    }

    pub fn sdfer(&self) -> &Sdfer {
        &self.sdfer
    }

    pub fn grayscale_atlas(&self) -> &GrayscaleAtlas {
        &self.grayscale_atlas
    }

    pub fn color_atlas(&self) -> &ColorAtlas {
        &self.color_atlas
    }

    pub fn grayscale_atlas_mut(&mut self) -> &mut GrayscaleAtlas {
        // No outstanding reservations may survive a page release.
        self.finish_glyphs();
        &mut self.grayscale_atlas
    }

    pub fn color_atlas_mut(&mut self) -> &mut ColorAtlas {
        &mut self.color_atlas
    }

    pub(crate) fn take_new_glyph_count(&mut self) -> usize {
        std::mem::take(&mut self.new_glyph_count)
    }

    pub fn rasterize_glyph(
        &mut self,
        font: &Font,
        glyph_id: GlyphId,
        dpxs_per_em: f32,
    ) -> Option<RasterizedGlyph> {
        self.rasterize_glyph_outline(font, glyph_id, dpxs_per_em, false)
            .or_else(|| self.rasterize_glyph_raster_image(font, glyph_id, dpxs_per_em))
    }

    // Draw submission needs UVs now, but pixels only at texture preparation.
    pub(super) fn rasterize_for_draw(
        &mut self,
        font: &Font,
        glyph_id: GlyphId,
        dpxs_per_em: f32,
    ) -> Option<RasterizedGlyph> {
        self.rasterize_glyph_outline(font, glyph_id, dpxs_per_em, true)
            .or_else(|| self.rasterize_glyph_raster_image(font, glyph_id, dpxs_per_em))
    }

    pub(crate) fn finish_glyphs(&mut self) {
        let Some(workers) = &mut self.workers else { return };
        if workers.pending.is_empty() { return; }
        // Workers take the oldest requests first. Help from the other end,
        // committing completed pixels as we go. Only wait once no queued
        // work remains, never behind an early expensive outline.
        workers.pending.reverse();
        workers.pending.retain(|job| {
            if job.result.get().is_none() && !job.claim() {
                return true;
            }
            job.finish(&mut self.sdfer, &mut self.grayscale_atlas);
            false
        });
        for job in workers.pending.drain(..) {
            job.finish(&mut self.sdfer, &mut self.grayscale_atlas);
        }
    }

    fn rasterize_glyph_outline(
        &mut self,
        font: &Font,
        glyph_id: GlyphId,
        dpxs_per_em: f32,
        defer: bool,
    ) -> Option<RasterizedGlyph> {
        let dpxs_per_em = if dpxs_per_em < 32.0 { 64.0 } else { 128.0 };
        let mut outline = None;
        let bounds_in_ems = font.glyph_outline_bounds_in_ems(glyph_id, &mut outline)?;
        let atlas_image_size = glyph_outline_image_size(bounds_in_ems.size, dpxs_per_em);
        let atlas_image_padding = self.sdfer.settings().padding;
        let (atlas_page, image) = self.grayscale_atlas.get_or_allocate_glyph_image(GlyphImageKey {
            font_id: font.id(),
            glyph_id,
            size: atlas_image_size + Size::from(atlas_image_padding) * 2,
        })?;
        let atlas_image_bounds = match image {
            GlyphImage::Cached(rect) => {
                // A synchronous reader needs this reservation, not a barrier
                // for every other glyph submitted by the draw pass.
                if let Some(workers) = self.workers.as_mut().filter(|_| !defer) {
                    if let Some(index) = workers.pending.iter().position(|job| {
                        job.page == atlas_page && job.bounds == rect
                    }) {
                        let job = workers.pending.swap_remove(index);
                        job.claim();
                        job.finish(&mut self.sdfer, &mut self.grayscale_atlas);
                    }
                }
                rect
            }
            GlyphImage::Allocated(sdf) => {
                let bounds = sdf.bounds();
                let job = SdfJob {
                    outline: outline.unwrap_or_else(|| font.glyph_outline(glyph_id).unwrap()),
                    dpxs_per_em,
                    size: atlas_image_size,
                    page: atlas_page,
                    bounds,
                    claimed: AtomicBool::new(false),
                    result: OnceLock::new(),
                };
                self.new_glyph_count += 1;
                self.render_outline(job, defer);
                bounds
            }
        };

        Some(RasterizedGlyph {
            atlas_kind: AtlasKind::Grayscale,
            atlas_page,
            atlas_size: self.grayscale_atlas.page_size(atlas_page).unwrap(),
            atlas_image_bounds,
            atlas_image_padding,
            origin_in_dpxs: bounds_in_ems.origin * dpxs_per_em,
            dpxs_per_em,
        })
    }

    fn render_outline(&mut self, job: SdfJob, defer: bool) {
        // Keep atypically large glyphs out of per-worker high-water buffers.
        if defer && !cfg!(target_arch = "wasm32")
            && job.bounds.size.width <= 256 && job.bounds.size.height <= 256
            && job.outline.command_count() <= 4096
        {
            let settings = self.sdfer.settings();
            let workers = self.workers.get_or_insert_with(|| SdfWorkers::start(settings));
            if workers.pending.len() == workers.limit {
                if let Some(index) = workers.pending.iter().position(|job| job.result.get().is_some()) {
                    workers.pending.swap_remove(index).finish(&mut self.sdfer, &mut self.grayscale_atlas);
                } else {
                    // Backpressure includes running jobs and uncommitted pixels,
                    // not just the channel. Never wait for space in the queue.
                    job.finish(&mut self.sdfer, &mut self.grayscale_atlas);
                    return;
                }
            }
            let job = Arc::new(job);
            if workers.sender.try_send(Arc::downgrade(&job)).is_ok() {
                workers.pending.push(job);
            } else {
                job.finish(&mut self.sdfer, &mut self.grayscale_atlas);
            }
            return;
        }
        job.finish(&mut self.sdfer, &mut self.grayscale_atlas);
    }

    fn rasterize_glyph_raster_image(
        &mut self,
        font: &Font,
        glyph_id: GlyphId,
        dpxs_per_em: f32,
    ) -> Option<RasterizedGlyph> {
        let mut raster_image = None;
        let metrics = font.raster_metrics(glyph_id, dpxs_per_em, &mut raster_image)?;
        let key = GlyphImageKey {
            font_id: font.id(),
            glyph_id,
            size: metrics.size + Size::from(2 * COLOR_PADDING),
        };
        let (atlas_page, image) = self.color_atlas.get_or_allocate_strike(key, metrics.pixels_per_em)?;
        let atlas_image_bounds = match image {
            GlyphImage::Cached(rect) => rect,
            GlyphImage::Allocated(image) => {
                let bounds = image.bounds();
                let inner = Rect::from(bounds.size).unpad(COLOR_PADDING);
                let raster_image = raster_image.unwrap_or_else(|| font.glyph_raster_image(glyph_id, dpxs_per_em).unwrap());
                raster_image.decode_with_buffer(&mut image.subimage_mut(inner), &mut self.png_buffer);
                self.new_glyph_count += 1;
                bounds
            }
        };
        Some(RasterizedGlyph {
            atlas_kind: AtlasKind::Color,
            atlas_page,
            atlas_size: self.color_atlas.page_size(atlas_page).unwrap(),
            atlas_image_bounds,
            atlas_image_padding: COLOR_PADDING,
            origin_in_dpxs: metrics.origin_in_dpxs,
            dpxs_per_em: metrics.pixels_per_em as f32,
        })
    }
}

// Only owned outline commands cross threads. Reservations are committed by
// the drawing thread in the same frame, never by a callback after upload.
struct SdfJob {
    outline: GlyphOutline,
    dpxs_per_em: f32,
    size: Size<usize>,
    page: usize,
    bounds: Rect<usize>,
    claimed: AtomicBool,
    result: OnceLock<Image2d<Unorm8>>,
}

impl SdfJob {
    fn claim(&self) -> bool {
        // Only ownership of the work is decided here; OnceLock publishes pixels.
        !self.claimed.swap(true, Ordering::Relaxed)
    }

    fn compute(&self, sdfer: &mut Sdfer) -> Image2d<Unorm8> {
        sdfer.outline_to_sdf(&self.outline, self.dpxs_per_em, self.size)
    }

    fn finish(&self, sdfer: &mut Sdfer, atlas: &mut GrayscaleAtlas) {
        let mut output = atlas.allocated_image_mut(self.page, self.bounds);
        let pixels = self.result.get_or_init(|| self.compute(sdfer));
        Sdfer::write_sdf(pixels, &mut output);
    }
}

struct SdfWorkers {
    sender: mpsc::SyncSender<Weak<SdfJob>>,
    pending: Vec<Arc<SdfJob>>,
    limit: usize,
}

impl SdfWorkers {
    fn start(settings: sdfer::Settings) -> Self {
        const JOBS_PER_WORKER: usize = 4;
        let count = std::thread::available_parallelism().map_or(0, |n| (n.get() - 1).min(3));
        let (sender, receiver) = mpsc::sync_channel::<Weak<SdfJob>>(count * JOBS_PER_WORKER);
        let receiver = Arc::new(Mutex::new(receiver));
        let mut limit = 0;
        for _ in 0..count {
            let receiver = receiver.clone();
            let thread = std::thread::Builder::new().name("makepad-glyph".into()).spawn(move || {
                let mut sdfer = Sdfer::new(settings);
                loop {
                    // Only dequeue under the lock; a shared FIFO lets whichever
                    // worker finishes first pick up the next complex glyph.
                    let queued = receiver.lock().unwrap().recv();
                    let Ok(job) = queued else { break };
                    let Some(job) = job.upgrade() else { continue };
                    if job.claim() {
                        job.result.get_or_init(|| job.compute(&mut sdfer));
                    }
                }
            });
            if thread.is_err() { break; }
            limit += JOBS_PER_WORKER;
        }
        Self { sender, pending: Vec::with_capacity(limit), limit }
    }
}

impl std::fmt::Debug for SdfWorkers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SdfWorkers").field("pending", &self.pending.len()).finish()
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
        let mut drawn = Vec::new();
        for (ch, size) in [('A', 12.0), ('j', 36.0), ('/', 14.0), ('O', 36.0), ('A', 32.0), ('i', 12.0)] {
            let id = font.ttf_parser_face().glyph_index(ch).unwrap().0;
            let glyph = font.rasterize_for_draw(id, size).unwrap();
            let hit = font.rasterize_for_draw(id, size).unwrap();
            assert_eq!(hit.atlas_page, glyph.atlas_page);
            assert_eq!(hit.atlas_image_bounds, glyph.atlas_image_bounds);
            drawn.push((id, size, glyph));
        }
        let mut rasterizer = rasterizer.borrow_mut();
        rasterizer.finish_glyphs();
        assert_eq!(rasterizer.take_new_glyph_count(), drawn.len());
        assert_eq!(rasterizer.take_new_glyph_count(), 0);
        for &(id, _, glyph) in &drawn {
            let outline = font.glyph_outline(id).unwrap();
            let size = glyph_outline_image_size(outline.size_in_ems(), glyph.dpxs_per_em);
            let mut coverage = Image::new(size);
            outline.rasterize(glyph.dpxs_per_em, &mut coverage.subimage_mut(size.into()));
            let mut expected = Image::new(glyph.atlas_image_bounds.size);
            Sdfer::new(rasterizer.sdfer.settings()).coverage_to_sdf(
                &coverage.subimage(size.into()),
                &mut expected.subimage_mut(glyph.atlas_image_bounds.size.into()),
            );
            let page = rasterizer.grayscale_atlas().image(glyph.atlas_page);
            assert_eq!(page.subimage(glyph.atlas_image_bounds).to_image(), expected);
        }
        let &(id, size, old) = drawn.iter().find(|(_, _, glyph)| glyph.atlas_page != 0).unwrap();
        let expected = rasterizer.grayscale_atlas().image(old.atlas_page).subimage(old.atlas_image_bounds).to_image();
        rasterizer.grayscale_atlas_mut().release_page(old.atlas_page);
        let new = rasterizer.rasterize_for_draw(&font, id, size).unwrap();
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
        let mut queued = rasterizer.borrow_mut();
        let mut reference = Rasterizer::new(Settings {
            sdfer: queued.sdfer.settings(),
            grayscale_atlas_size: queued.grayscale_atlas.size(),
            color_atlas_size: queued.color_atlas.size(),
        });
        let mut drawn = Vec::new();
        for (i, ch) in "가나다라마바사아자차카타파하한글입력창테스트한글".chars().enumerate() {
            let id = font.ttf_parser_face().glyph_index(ch).unwrap().0;
            let size = if i % 3 == 0 { 36.0 } else { 16.0 };
            let glyph = queued.rasterize_for_draw(&font, id, size).unwrap();
            drawn.push((id, size, glyph));
        }
        let (id, size, first) = drawn[0];
        let hit = queued.rasterize_glyph(&font, id, size).unwrap();
        assert_eq!(hit.atlas_image_bounds, first.atlas_image_bounds);
        assert!(queued.grayscale_atlas.image(hit.atlas_page).subimage(hit.atlas_image_bounds)
            .to_image().as_pixels().iter().any(|pixel| pixel.r() != 0));
        queued.finish_glyphs();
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
