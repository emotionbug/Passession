use {
    super::{
        font::{FontId, GlyphId},
        geom::{Point, Rect, Size},
        image::{Image, Bgra, Subimage, SubimageMut, R},
        num::Zero,
    },
    std::{collections::HashMap, fs::File, io::BufWriter, path::Path, slice},
};

#[derive(Clone, Debug)]
pub struct FontAtlas<T> {
    size: Size<usize>,
    pages: Vec<Option<AtlasPage<T>>>,
    current_page: usize,
    cached_glyph_image_rects: HashMap<(FontId, GlyphId, u16, Size<usize>), (usize, Rect<usize>)>,
}

#[derive(Clone, Debug)]
struct AtlasPage<T> {
    image: Image<T>,
    dirty_rect: Option<Rect<usize>>,
    current_point: Point<usize>,
    current_row_height: usize,
}

impl<T: Clone + Default> AtlasPage<T> {
    fn new(size: Size<usize>) -> Self {
        Self {
            image: Image::new(size),
            dirty_rect: None,
            current_point: Point::ZERO,
            current_row_height: 0,
        }
    }

    fn allocate(&mut self, size: Size<usize>) -> Option<Rect<usize>> {
        let mut origin = self.current_point;
        let mut row_height = self.current_row_height;
        if size.width > self.image.size().width {
            return None;
        }
        if origin.x + size.width > self.image.size().width {
            origin.x = 0;
            origin.y += row_height;
            row_height = 0;
        }
        if origin.y + size.height > self.image.size().height {
            return None;
        }
        self.current_point = Point::new(origin.x + size.width, origin.y);
        self.current_row_height = row_height.max(size.height);
        let rect = Rect::new(origin, size);
        self.dirty_rect = Some(self.dirty_rect.map_or(rect, |dirty| dirty.union(rect)));
        Some(rect)
    }
}

impl<T: Clone + Default> FontAtlas<T> {
    pub fn new(size: Size<usize>) -> Self {
        Self {
            size,
            pages: Vec::new(),
            current_page: 0,
            cached_glyph_image_rects: HashMap::new(),
        }
    }

    /// Maximum page dimensions. Live pages never resize: retained UVs are
    /// normalized against the dimensions chosen when the page was created.
    pub fn size(&self) -> Size<usize> {
        self.size
    }

    pub(crate) fn page_size(&self, page: usize) -> Option<Size<usize>> {
        Some(self.pages.get(page)?.as_ref()?.image.size())
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn has_page(&self, page: usize) -> bool {
        self.pages.get(page).is_some_and(Option::is_some)
    }

    pub fn image(&self, page: usize) -> &Image<T> {
        &self.pages[page].as_ref().unwrap().image
    }

    pub unsafe fn replace_pixels(&mut self, page: usize, pixels: Vec<T>) -> Vec<T> {
        self.pages[page].as_mut().unwrap().image.replace_pixels(pixels)
    }

    pub fn take_dirty_image(&mut self, page: usize) -> Subimage<'_, T> {
        let page = self.pages[page].as_mut().unwrap();
        let dirty_rect = page.dirty_rect.take().unwrap_or(Rect::ZERO);
        page.image.subimage(dirty_rect)
    }

    /// The caller must first prove no retained draw call references this page.
    pub fn release_page(&mut self, page: usize) {
        self.retain_pages(|id| id != page);
    }

    pub(super) fn retain_pages(&mut self, mut keep: impl FnMut(usize) -> bool) {
        let mut retired = false;
        for (id, slot) in self.pages.iter_mut().enumerate() {
            if slot.is_some() && !keep(id) {
                *slot = None;
                retired = true;
            }
        }
        if !retired {
            return;
        }
        while self.pages.last().is_some_and(Option::is_none) {
            self.pages.pop();
        }
        if !self.has_page(self.current_page) {
            self.current_page = self.pages.len().saturating_sub(1);
        }
        if self.pages.is_empty() {
            self.cached_glyph_image_rects = HashMap::new();
        } else {
            self.cached_glyph_image_rects.retain(|_, (id, _)| {
                self.pages.get(*id).is_some_and(Option::is_some)
            });
        }
    }

    pub fn get_or_allocate_glyph_image(&mut self, key: GlyphImageKey) -> Option<(usize, GlyphImage<'_, T>)> {
        self.get_or_allocate_strike(key, 0)
    }

    // Two bitmap strikes can have identical pixel dimensions but different art.
    pub(super) fn get_or_allocate_strike(&mut self, key: GlyphImageKey, ppem: u16) -> Option<(usize, GlyphImage<'_, T>)> {
        let size = key.size;
        let key = (key.font_id, key.glyph_id, ppem, size);
        let entry = match self.cached_glyph_image_rects.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let &(page, rect) = entry.get();
                return Some((page, GlyphImage::Cached(rect)));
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
            self.pages[page].as_mut().unwrap().allocate(size).unwrap()
        };
        entry.insert((page, rect));
        Some((page, GlyphImage::Allocated(self.allocated_image_mut(page, rect))))
    }

    pub(super) fn allocated_image_mut(&mut self, page: usize, rect: Rect<usize>) -> SubimageMut<'_, T> {
        self.pages[page].as_mut().unwrap().image.subimage_mut(rect)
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
        atlas.retain_pages(|_| false);
        assert_eq!(atlas.page_count(), 0);
        let (page, GlyphImage::Allocated(glyph)) = atlas.get_or_allocate_glyph_image(key(1, 12)).unwrap() else { panic!() };
        assert_eq!(page, 0);
        assert_eq!(glyph[Point::ZERO], R::default());
    }

    #[test]
    fn glyph_dirty_rect_covers_only_new_glyphs_after_upload() {
        let mut atlas = GrayscaleAtlas::new(Size::new(8, 8));
        atlas.get_or_allocate_glyph_image(key(1, 3)).unwrap();
        assert_eq!(atlas.take_dirty_image(0).bounds(), Rect::from(Size::new(3, 3)));
        atlas.get_or_allocate_glyph_image(key(2, 2)).unwrap();
        atlas.get_or_allocate_glyph_image(key(3, 3)).unwrap();
        assert_eq!(
            atlas.take_dirty_image(0).bounds(),
            Rect::new(Point::new(3, 0), Size::new(5, 3)),
        );
        atlas.get_or_allocate_glyph_image(key(4, 2)).unwrap();
        assert_eq!(
            atlas.take_dirty_image(0).bounds(),
            Rect::new(Point::new(0, 3), Size::new(2, 2)),
        );
        assert_eq!(atlas.take_dirty_image(0).bounds(), Rect::ZERO);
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
