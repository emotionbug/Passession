use {
    super::{
        font::{FontId, GlyphId},
        geom::{Point, Rect, Size},
        image::{Image, Bgra, SubimageMut, R},
        num::Zero,
    },
    makepad_platform::{PointUsize, RectUsize, SizeUsize, SmallVec, TextureUpdated},
    std::{collections::HashMap, fs::File, io::BufWriter, path::Path, slice},
};

type StrikeKey = (FontId, GlyphId, u16, Size<usize>);

#[derive(Clone, Debug)]
pub struct FontAtlas<T> {
    size: Size<usize>,
    pages: Vec<Option<AtlasPage<T>>>,
    dirty_pages: Vec<usize>,
    current_page: usize,
    release_epoch: u64,
    cached_glyph_image_rects: HashMap<StrikeKey, (usize, Rect<usize>)>,
}

#[derive(Clone, Debug)]
struct AtlasPage<T> {
    size: Size<usize>,
    // Before publication the page owns its pixels. Afterwards they stay
    // in the texture, including between worker wakes and retained draws.
    image: Option<Image<T>>,
    dirty: TextureUpdated,
    patches: SmallVec<[RectUsize; 2]>,
    staged: Vec<(Rect<usize>, Image<T>)>,
    // Retiring one page must not walk the glyph cache of every live window.
    strikes: Vec<StrikeKey>,
    current_point: Point<usize>,
    current_row_height: usize,
}

impl<T: Clone + Default> AtlasPage<T> {
    fn new(size: Size<usize>) -> Self {
        Self {
            size,
            image: Some(Image::new(size)),
            // A new (including recycled) page always initializes every texel.
            dirty: TextureUpdated::Full,
            patches: SmallVec::new(),
            staged: Vec::new(),
            strikes: Vec::new(),
            current_point: Point::ZERO,
            current_row_height: 0,
        }
    }

    fn allocate(&mut self, size: Size<usize>) -> Option<Rect<usize>> {
        let mut origin = self.current_point;
        let mut row_height = self.current_row_height;
        if size.width > self.size.width {
            return None;
        }
        if origin.x + size.width > self.size.width {
            origin.x = 0;
            origin.y += row_height;
            row_height = 0;
        }
        if origin.y + size.height > self.size.height {
            return None;
        }
        self.current_point = Point::new(origin.x + size.width, origin.y);
        self.current_row_height = row_height.max(size.height);
        Some(Rect::new(origin, size))
    }
}

impl<T: Clone + Default> FontAtlas<T> {
    pub fn new(size: Size<usize>) -> Self {
        Self {
            size,
            pages: Vec::new(),
            dirty_pages: Vec::new(),
            current_page: 0,
            release_epoch: 0,
            cached_glyph_image_rects: HashMap::new(),
        }
    }

    /// Maximum page dimensions. Live pages never resize: retained UVs are
    /// normalized against the dimensions chosen when the page was created.
    pub fn size(&self) -> Size<usize> {
        self.size
    }

    pub(crate) fn page_size(&self, page: usize) -> Option<Size<usize>> {
        Some(self.pages.get(page)?.as_ref()?.size)
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn has_page(&self, page: usize) -> bool {
        self.pages.get(page).is_some_and(Option::is_some)
    }

    /// Standalone rasterizers keep their image here. Published pages are
    /// readable through the texture, without a duplicate CPU allocation.
    pub fn image(&self, page: usize) -> &Image<T> {
        self.pages[page].as_ref().unwrap().image.as_ref().expect("page published to texture")
    }

    pub(super) fn next_dirty(&mut self) -> Option<usize> {
        self.dirty_pages.pop()
    }

    pub(super) fn take_updates(&mut self, page: usize) -> (TextureUpdated, &[RectUsize]) {
        let page = self.pages[page].as_mut().unwrap();
        let dirty = std::mem::take(&mut page.dirty);
        if dirty.is_empty() { return (dirty, &[]); }
        (dirty, &page.patches)
    }

    pub(super) fn publish<'a>(&mut self, page: usize, pixels: impl FnOnce() -> &'a mut [T]) -> Vec<T>
    where T: 'a {
        let page = self.pages[page].as_mut().unwrap();
        if let Some(image) = page.image.take() { return image.into_pixels(); }
        if !page.staged.is_empty() {
            let pixels = pixels();
            for (rect, image) in page.staged.drain(..) {
                let mut target = SubimageMut::from_pixels(pixels, page.size, rect);
                for (y, row) in image.as_pixels().chunks_exact(rect.size.width).enumerate() {
                    target.row_mut(y).clone_from_slice(row);
                }
            }
        }
        Vec::new()
    }

    pub(super) fn release_epoch(&self) -> u64 {
        self.release_epoch
    }

    /// The caller must first prove no retained draw call references this page.
    pub fn release_page(&mut self, page: usize) {
        let Some(retired) = self.pages.get_mut(page).and_then(Option::take) else { return };
        self.release_epoch = self.release_epoch.wrapping_add(1);
        self.dirty_pages.retain(|&id| id != page);
        while self.pages.last().is_some_and(Option::is_none) {
            self.pages.pop();
        }
        if !self.has_page(self.current_page) {
            self.current_page = self.pages.len().saturating_sub(1);
        }
        if self.pages.is_empty() {
            self.cached_glyph_image_rects = HashMap::new();
        } else {
            for key in retired.strikes {
                self.cached_glyph_image_rects.remove(&key);
            }
        }
    }

    pub fn get_or_allocate_glyph_image(&mut self, key: GlyphImageKey) -> Option<(usize, GlyphImage<'_, T>)> {
        let (page, rect, new) = self.reserve_strike(key, 0)?;
        let image = if new {
            GlyphImage::Allocated(self.write_image(page, rect, false, || None))
        } else {
            GlyphImage::Cached(rect)
        };
        Some((page, image))
    }

    pub(super) fn cached_strike(&self, key: &GlyphImageKey, ppem: u16) -> Option<(usize, Rect<usize>)> {
        self.cached_glyph_image_rects.get(&(key.font_id, key.glyph_id, ppem, key.size)).copied()
    }

    /// Reserve UVs without uploading blank pixels. Returns page, bounds and
    /// whether this is a new reservation. Strikes of equal size can differ.
    pub(super) fn reserve_strike(&mut self, key: GlyphImageKey, ppem: u16) -> Option<(usize, Rect<usize>, bool)> {
        let size = key.size;
        let key = (key.font_id, key.glyph_id, ppem, size);
        let entry = match self.cached_glyph_image_rects.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let &(page, rect) = entry.get();
                return Some((page, rect, false));
            }
            std::collections::hash_map::Entry::Vacant(entry) => entry,
        };
        // An oversized glyph cannot fit on any page; do not allocate pages forever.
        if size.width > self.size.width || size.height > self.size.height {
            return None;
        }
        let mut page = self.current_page;
        let allocated = self.pages.get_mut(page).and_then(Option::as_mut).and_then(|p| p.allocate(size));
        let rect = if let Some(rect) = allocated {
            rect
        } else {
            page = self.pages.iter().position(Option::is_none).unwrap_or(self.pages.len());
            // Start at 1 MiB per used format. Grow new pages geometrically
            // up to the configured ceiling, accommodating large first glyphs.
            let initial: usize = if std::mem::size_of::<T>() == 1 { 1024 } else { 512 };
            let side = (initial << page.min(2)).max(size.width.max(size.height).next_power_of_two());
            let dimensions = Size::new(side.min(self.size.width), side.min(self.size.height));
            let fresh = Some(AtlasPage::new(dimensions));
            if page == self.pages.len() {
                self.pages.push(fresh);
            } else {
                self.pages[page] = fresh;
            }
            self.current_page = page;
            self.dirty_pages.push(page);
            self.pages[page].as_mut().unwrap().allocate(size).unwrap()
        };
        self.pages[page].as_mut().unwrap().strikes.push(key);
        entry.insert((page, rect));
        Some((page, rect, true))
    }

    pub(super) fn write_image<'a>(&'a mut self, id: usize, rect: Rect<usize>, patch: bool,
        pixels: impl FnOnce() -> Option<&'a mut [T]>,
    ) -> SubimageMut<'a, T> {
        let page = self.pages[id].as_mut().unwrap();
        if page.dirty.is_empty() {
            self.dirty_pages.push(id);
            page.patches.clear();
        }
        let dirty = RectUsize::new(
            PointUsize::new(rect.origin.x, rect.origin.y),
            SizeUsize::new(rect.size.width, rect.size.height),
        );
        page.dirty.update(Some(dirty), std::mem::size_of::<T>());
        if patch { page.patches.push(dirty); }
        if let Some(image) = &mut page.image { return image.subimage_mut(rect); }
        if let Some(pixels) = pixels() {
            return SubimageMut::from_pixels(pixels, page.size, rect);
        }
        // An explicit rasterization without a Cx cannot access the texture.
        // Stage only that glyph, never the rest of a published page.
        page.staged.push((rect, Image::new(rect.size)));
        page.staged.last_mut().unwrap().1.subimage_mut(rect.size.into())
    }
}

pub type GrayscaleAtlas = FontAtlas<R>;

impl GrayscaleAtlas {
    pub fn save_to_png(&self, page: usize, path: impl AsRef<Path>) {
        let file = File::create(path).unwrap();
        let writer = BufWriter::new(file);
        let size = self.image(page).size();
        let mut encoder = png::Encoder::new(writer, size.width as u32, size.height as u32);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        let pixels = self.image(page).as_pixels();
        let data = unsafe { slice::from_raw_parts(pixels.as_ptr() as *const u8, pixels.len()) };
        writer.write_image_data(&data).unwrap();
    }
}

pub type ColorAtlas = FontAtlas<Bgra>;

impl ColorAtlas {
    pub fn save_to_png(&self, page: usize, path: impl AsRef<Path>) {
        let file = File::create(path).unwrap();
        let writer = BufWriter::new(file);
        let size = self.image(page).size();
        let mut encoder = png::Encoder::new(writer, size.width as u32, size.height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        let pixels = self.image(page).as_pixels();
        let data = unsafe { slice::from_raw_parts(pixels.as_ptr() as *const u8, pixels.len() * 4) };
        writer.write_image_data(&data).unwrap();
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct GlyphImageKey {
    pub font_id: FontId,
    pub glyph_id: GlyphId,
    pub size: Size<usize>,
}

#[derive(Debug)]
pub enum GlyphImage<'a, T> {
    Cached(Rect<usize>),
    Allocated(SubimageMut<'a, T>),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: GlyphId, size: usize) -> GlyphImageKey {
        GlyphImageKey { font_id: FontId::from("atlas-page-test"), glyph_id: id, size: Size::new(size, size) }
    }

    #[test]
    fn atlas_grows_without_rescaling_live_pages_and_can_release_page_zero() {
        let mut atlas = GrayscaleAtlas::new(Size::new(4096, 4096));
        assert!(atlas.get_or_allocate_glyph_image(key(0, 4097)).is_none());
        assert_eq!(atlas.page_count(), 0);
        let (first, GlyphImage::Allocated(mut glyph)) = atlas.get_or_allocate_glyph_image(key(1, 12)).unwrap() else { panic!() };
        glyph[Point::ZERO] = R::new(77);
        let initial = atlas.image(first).size();
        assert!(initial.width < atlas.size().width);
        let larger = initial.width + 1;
        let (second, _) = atlas.get_or_allocate_glyph_image(key(2, larger)).unwrap();
        assert!(atlas.image(second).size().width >= larger);
        assert_eq!(atlas.image(first).size(), initial);
        assert_eq!(atlas.image(first)[Point::ZERO], R::new(77));
        atlas.release_page(first);
        assert!(!atlas.has_page(first));
        assert!(matches!(atlas.get_or_allocate_glyph_image(key(2, larger)), Some((1, GlyphImage::Cached(_)))));
        assert!(matches!(atlas.get_or_allocate_glyph_image(key(1, 12)), Some((_, GlyphImage::Allocated(_)))));
        for id in 0..atlas.page_count() { atlas.release_page(id); }
        assert_eq!(atlas.page_count(), 0);
        let (page, GlyphImage::Allocated(glyph)) = atlas.get_or_allocate_glyph_image(key(1, 12)).unwrap() else { panic!() };
        assert_eq!(page, 0);
        assert_eq!(glyph[Point::ZERO], R::default());
    }

    #[test]
    fn glyph_dirty_rect_covers_only_new_glyphs_after_upload() {
        let mut atlas = GrayscaleAtlas::new(Size::new(8, 8));
        atlas.get_or_allocate_glyph_image(key(1, 3)).unwrap();
        assert!(matches!(atlas.take_updates(0), (TextureUpdated::Full, patches) if patches.is_empty()));
        atlas.get_or_allocate_glyph_image(key(2, 2)).unwrap();
        atlas.get_or_allocate_glyph_image(key(3, 3)).unwrap();
        let (TextureUpdated::Partial(dirty), patches) = atlas.take_updates(0) else { panic!() };
        assert!(patches.is_empty());
        let [run] = dirty.rects() else { panic!() };
        assert_eq!((run.origin.x, run.origin.y), (3, 0));
        assert_eq!(run.size, SizeUsize::new(5, 3));
        atlas.get_or_allocate_glyph_image(key(4, 2)).unwrap();
        let (TextureUpdated::Partial(dirty), patches) = atlas.take_updates(0) else { panic!() };
        assert!(patches.is_empty());
        let [run] = dirty.rects() else { panic!() };
        assert_eq!((run.origin.x, run.origin.y), (0, 3));
        assert_eq!(run.size, SizeUsize::new(2, 2));
        atlas.get_or_allocate_glyph_image(key(3, 3)).unwrap();
        assert!(matches!(atlas.take_updates(0), (TextureUpdated::Empty, patches) if patches.is_empty()));
    }

    #[test]
    fn opposite_ends_of_wrapped_row_do_not_dirty_intervening_texels() {
        let mut atlas = ColorAtlas::new(Size::new(512, 64));
        let mut first = key(1, 24);
        first.size.width = 488;
        atlas.get_or_allocate_glyph_image(first).unwrap();
        atlas.take_updates(0);
        atlas.get_or_allocate_glyph_image(key(2, 24)).unwrap();
        atlas.get_or_allocate_glyph_image(key(3, 24)).unwrap();
        let (TextureUpdated::Partial(dirty), patches) = atlas.take_updates(0) else { panic!() };
        assert!(patches.is_empty());
        let mut rects: Vec<_> = dirty.rects().iter().map(|r| {
            (r.origin.x, r.origin.y, r.size.width, r.size.height)
        }).collect();
        rects.sort_unstable();
        assert_eq!(rects, [(0, 24, 24, 24), (488, 0, 24, 24)]);
    }

    #[test]
    fn late_strike_writes_reupload_reserved_pixels_but_recycled_pages_start_clean() {
        let mut atlas = ColorAtlas::new(Size::new(32, 32));
        let glyph = key(1, 8);
        atlas.reserve_strike(glyph.clone(), 16).unwrap();
        atlas.take_updates(0);
        let (page, bounds, true) = atlas.reserve_strike(glyph.clone(), 32).unwrap() else { panic!() };
        assert_eq!(atlas.cached_strike(&glyph, 32), Some((page, bounds)));
        assert_eq!(atlas.reserve_strike(glyph.clone(), 32), Some((page, bounds, false)));
        assert!(matches!(atlas.take_updates(page), (TextureUpdated::Empty, patches) if patches.is_empty()));
        atlas.write_image(page, bounds, true, || None)[Point::ZERO] = Bgra { bits: 42 };
        let (TextureUpdated::Partial(dirty), patches) = atlas.take_updates(page) else { panic!() };
        for regions in [patches, dirty.rects()] {
            let [run] = regions else { panic!("expected one late glyph patch") };
            assert_eq!((run.origin.x, run.origin.y), (8, 0));
            assert_eq!(run.size, SizeUsize::new(8, 8));
        }
        assert!(matches!(atlas.take_updates(page), (TextureUpdated::Empty, patches) if patches.is_empty()));
        let epoch = atlas.release_epoch();
        atlas.release_page(page);
        assert_ne!(atlas.release_epoch(), epoch);
        assert!(atlas.cached_strike(&glyph, 32).is_none());
        atlas.reserve_strike(glyph, 16).unwrap();
        assert!(matches!(atlas.take_updates(page), (TextureUpdated::Full, patches) if patches.is_empty()));
        assert_eq!(atlas.image(page)[bounds.origin], Bgra::default());
    }

    #[test]
    fn atlas_overflow_preserves_existing_glyph_pixels_and_coordinates() {
        let mut atlas = GrayscaleAtlas::new(Size::new(4, 4));
        let (first, GlyphImage::Allocated(mut image)) = atlas.get_or_allocate_glyph_image(key(1, 4)).unwrap() else { panic!() };
        image[Point::ZERO] = R { bits: 173 };
        let (second, GlyphImage::Allocated(mut image)) = atlas.get_or_allocate_glyph_image(key(2, 4)).unwrap() else { panic!() };
        image[Point::ZERO] = R { bits: 91 };
        assert_ne!(first, second);
        let (cached, GlyphImage::Cached(rect)) = atlas.get_or_allocate_glyph_image(key(1, 4)).unwrap() else { panic!() };
        assert_eq!(cached, first);
        assert_eq!(rect.origin, Point::ZERO);
        assert_eq!(atlas.image(first)[rect.origin].bits, 173);
        assert_eq!(atlas.image(second)[Point::ZERO].bits, 91);
    }

    #[test]
    fn atlas_recycles_only_the_released_page_and_invalidates_its_keys() {
        let mut atlas = GrayscaleAtlas::new(Size::new(4, 4));
        atlas.get_or_allocate_glyph_image(key(1, 4)).unwrap();
        let (released, _) = atlas.get_or_allocate_glyph_image(key(2, 4)).unwrap();
        let (retained, _) = atlas.get_or_allocate_glyph_image(key(3, 4)).unwrap();
        atlas.release_page(released);
        let (reused, glyph) = atlas.get_or_allocate_glyph_image(key(2, 4)).unwrap();
        assert_eq!(reused, released);
        assert!(matches!(glyph, GlyphImage::Allocated(_)));
        let (cached, glyph) = atlas.get_or_allocate_glyph_image(key(3, 4)).unwrap();
        assert_eq!(cached, retained);
        assert!(matches!(glyph, GlyphImage::Cached(_)));
        assert_eq!(atlas.page_count(), 3);
    }

    #[test]
    fn oversized_glyph_does_not_allocate_or_displace_cached_glyphs() {
        let mut atlas = GrayscaleAtlas::new(Size::new(4, 4));
        atlas.get_or_allocate_glyph_image(key(1, 4)).unwrap();
        assert!(atlas.get_or_allocate_glyph_image(key(2, 5)).is_none());
        assert_eq!(atlas.page_count(), 1);
        assert!(matches!(atlas.get_or_allocate_glyph_image(key(1, 4)), Some((0, GlyphImage::Cached(_)))));
    }
}
