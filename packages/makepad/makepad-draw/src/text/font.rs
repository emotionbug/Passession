use {
    super::{
        font_face::FontFace,
        geom::{Point, Rect, Size},
        glyph_outline,
        glyph_outline::GlyphOutline,
        glyph_raster_image::{GlyphRasterImage, RasterMetrics, COLOR_PADDING},
        intern::Intern,
        rasterizer::{DrawOwner, RasterizedGlyph, Rasterizer},
    },
    rustybuzz::ttf_parser,
    std::{
        cell::RefCell,
        collections::HashMap,
        hash::{Hash, Hasher},
        rc::Rc,
        sync::Arc,
    },
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FontId(u64);

impl From<u64> for FontId {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<&str> for FontId {
    fn from(value: &str) -> Self {
        Self(value.intern().as_ptr() as u64)
    }
}

#[derive(Debug)]
pub struct Font {
    id: FontId,
    rasterizer: Rc<RefCell<Rasterizer>>,
    face: Arc<FontFace>,
    ascender_fudge_in_ems: f32,
    descender_fudge_in_ems: f32,
    cached_glyph_outline_bounds_in_ems: RefCell<HashMap<GlyphId, Option<Rect<f32>>>>,
    outline_paint_bounds: (Point<f32>, Point<f32>),
    bitmap_strikes: Vec<u16>,
    cached_paint_bounds_in_ems: RefCell<HashMap<GlyphId, Rect<f32>>>,
    cached_raster_metrics: RefCell<HashMap<(GlyphId, u16), Option<RasterMetrics>>>,
}

impl Font {
    pub fn new(
        id: FontId,
        rasterizer: Rc<RefCell<Rasterizer>>,
        face: FontFace,
        ascender_fudge_in_ems: f32,
        descender_fudge_in_ems: f32,
    ) -> Self {
        Self {
            id,
            outline_paint_bounds: {
                // The 64 dpx/em tier has the larger padding and pixel-rounding fringe.
                let fringe = (rasterizer.borrow().sdfer().settings().padding as f32 + 1.0) / 64.0;
                let face = face.as_ttf_parser_face();
                let units = face.units_per_em() as f32;
                let bbox = face.global_bounding_box();
                (
                    Point::new(bbox.x_min as f32 / units - fringe, -bbox.y_max as f32 / units - fringe),
                    Point::new(bbox.x_max as f32 / units + fringe, -bbox.y_min as f32 / units + fringe),
                )
            },
            bitmap_strikes: bitmap_strikes(face.as_ttf_parser_face()),
            rasterizer,
            face: Arc::new(face),
            ascender_fudge_in_ems,
            descender_fudge_in_ems,
            cached_glyph_outline_bounds_in_ems: RefCell::new(HashMap::new()),
            cached_paint_bounds_in_ems: RefCell::new(HashMap::new()),
            cached_raster_metrics: RefCell::new(HashMap::new()),
        }
    }

    pub fn id(&self) -> FontId {
        self.id
    }

    pub(super) fn ttf_parser_face(&self) -> &ttf_parser::Face<'_> {
        self.face.as_ttf_parser_face()
    }

    pub(super) fn rustybuzz_face(&self) -> &rustybuzz::Face<'_> {
        self.face.as_rustybuzz_face()
    }

    pub fn units_per_em(&self) -> f32 {
        self.ttf_parser_face().units_per_em() as f32
    }

    pub fn ascender_in_ems(&self) -> f32 {
        self.ttf_parser_face().ascender() as f32 / self.units_per_em() + self.ascender_fudge_in_ems
    }

    pub fn descender_in_ems(&self) -> f32 {
        self.ttf_parser_face().descender() as f32 / self.units_per_em()
            + self.descender_fudge_in_ems
    }

    pub fn line_gap_in_ems(&self) -> f32 {
        self.ttf_parser_face().line_gap() as f32 / self.units_per_em()
    }

    /// Conservative bounds for every raster size used by Rasterizer. Cached per
    /// glyph; background layout transfers the resulting rectangle, not this cache.
    pub(super) fn paint_bounds_in_ems(&self, glyph_id: GlyphId) -> Rect<f32> {
        let (min, max) = self.outline_paint_bounds;
        if self.bitmap_strikes.is_empty() {
            return Rect::new(min, max - min);
        }
        if let Some(bounds) = self.cached_paint_bounds_in_ems.borrow().get(&glyph_id) {
            return *bounds;
        }
        let face = self.ttf_parser_face();
        let (mut left, mut top) = (min.x, min.y);
        let (mut right, mut bottom) = (max.x, max.y);
        let mut include = |image: ttf_parser::RasterGlyphImage<'_>| {
            if image.pixels_per_em == 0 {
                left = f32::NEG_INFINITY;
                top = f32::NEG_INFINITY;
                right = f32::INFINITY;
                bottom = f32::INFINITY;
                return;
            }
            let em = image.pixels_per_em as f32;
            let pad = COLOR_PADDING as f32;
            let mut width = image.width as f32;
            let mut height = image.height as f32;
            if let Some(png) = GlyphRasterImage::from_raster_glyph_image(image) {
                let size = png.size_in_dpxs();
                width = width.max(size.width);
                height = height.max(size.height);
            }
            left = left.min((image.x as f32 - pad) / em);
            right = right.max((image.x as f32 + width + pad) / em);
            top = top.min((-image.y as f32 - height - pad) / em);
            bottom = bottom.max((-image.y as f32 + pad) / em);
        };
        let id = ttf_parser::GlyphId(glyph_id);
        if let Some(table) = face.tables().sbix {
            for strike in table.strikes {
                if let Some(image) = strike.get(id) { include(image); }
            }
        }
        if face.tables().cbdt.is_some() || face.tables().ebdt.is_some() || face.tables().bdat.is_some() {
            for &ppem in &self.bitmap_strikes {
                if let Some(image) = face.glyph_raster_image(id, ppem) { include(image); }
            }
        }
        let bounds = Rect::new(Point::new(left, top), Size::new(right - left, bottom - top));
        self.cached_paint_bounds_in_ems.borrow_mut().insert(glyph_id, bounds);
        bounds
    }

    pub(super) fn face(&self) -> &Arc<FontFace> {
        &self.face
    }

    pub fn glyph_outline(&self, glyph_id: GlyphId) -> Option<GlyphOutline> {
        self.face.glyph_outline(glyph_id)
    }

    pub fn glyph_outline_bounds_in_ems(
        &self,
        glyph_id: GlyphId,
        out_outline: &mut Option<GlyphOutline>,
    ) -> Option<Rect<f32>> {
        if let Some(bounds_in_ems) = self
            .cached_glyph_outline_bounds_in_ems
            .borrow()
            .get(&glyph_id)
        {
            return *bounds_in_ems;
        }
        *out_outline = self.glyph_outline(glyph_id);
        let bounds = out_outline.as_ref().map(GlyphOutline::bounds_in_ems);
        self.cached_glyph_outline_bounds_in_ems.borrow_mut().insert(glyph_id, bounds);
        bounds
    }

    pub fn glyph_raster_image(
        &self,
        glyph_id: GlyphId,
        dpxs_per_em: f32,
    ) -> Option<GlyphRasterImage<'_>> {
        self.face.glyph_raster_image(glyph_id, dpxs_per_em as u16)
    }

    pub(super) fn raster_metrics<'a>(
        &'a self,
        glyph_id: GlyphId,
        dpxs_per_em: f32,
        image: &mut Option<GlyphRasterImage<'a>>,
    ) -> Option<RasterMetrics> {
        if self.bitmap_strikes.is_empty() {
            return None;
        }
        // The parser selects the next larger strike, or the largest one.
        // Cache by selection interval, not by every requested display scale.
        let ppem = dpxs_per_em as u16;
        let interval = self.bitmap_strikes.partition_point(|&size| size < ppem);
        let key = (glyph_id, if ppem == 0 { 0 } else {
            self.bitmap_strikes[interval.min(self.bitmap_strikes.len() - 1)]
        });
        if let Some(metrics) = self.cached_raster_metrics.borrow().get(&key) {
            return *metrics;
        }
        *image = self.glyph_raster_image(glyph_id, dpxs_per_em);
        let metrics = image.as_ref().map(GlyphRasterImage::metrics);
        self.cached_raster_metrics.borrow_mut().insert(key, metrics);
        metrics
    }

    pub(crate) fn rasterize_for_draw(
        &self, draw: &mut crate::CxDraw, glyph_id: GlyphId, dpxs_per_em: f32, owner: DrawOwner,
    ) -> Option<RasterizedGlyph> {
        self.rasterizer.borrow_mut().rasterize_for_draw(self, glyph_id, dpxs_per_em, owner, Some(draw))
    }

    pub fn rasterize_glyph(&self, glyph_id: GlyphId, dpxs_per_em: f32) -> Option<RasterizedGlyph> {
        self.rasterizer
            .borrow_mut()
            .rasterize_glyph(self, glyph_id, dpxs_per_em)
    }
}

// Workers share only the immutable, already varied face. They never access
// the UI font's caches, the layout that requested the glyph, or the atlas.
impl FontFace {
    pub(super) fn glyph_outline(&self, glyph_id: GlyphId) -> Option<GlyphOutline> {
        let face = self.as_ttf_parser_face();
        let mut builder = glyph_outline::Builder::new();
        let bounds = face.outline_glyph(ttf_parser::GlyphId(glyph_id), &mut builder)?;
        let min = Point::new(bounds.x_min as f32, bounds.y_min as f32);
        let max = Point::new(bounds.x_max as f32, bounds.y_max as f32);
        Some(builder.finish(Rect::new(min, max - min), face.units_per_em() as f32))
    }

    pub(super) fn glyph_raster_image(&self, glyph_id: GlyphId, ppem: u16) -> Option<GlyphRasterImage<'_>> {
        let image = self.as_ttf_parser_face().glyph_raster_image(ttf_parser::GlyphId(glyph_id), ppem)?;
        GlyphRasterImage::from_raster_glyph_image(image)
    }
}

// Collect actual sizes once per face. ttf-parser exposes sbix strikes but
// not the BitmapSize records shared by bloc, EBLC and CBLC. Their 48-byte
// records follow an 8-byte header; ppemX at offset 44 drives selection.
fn bitmap_strikes(face: &ttf_parser::Face<'_>) -> Vec<u16> {
    let tables = face.tables();
    let mut sizes = Vec::new();
    if let Some(table) = tables.sbix {
        sizes.extend(table.strikes.into_iter().map(|strike| strike.pixels_per_em));
    }
    for (present, tag) in [
        (tables.bdat.is_some(), b"bloc"),
        (tables.ebdt.is_some(), b"EBLC"),
        (tables.cbdt.is_some(), b"CBLC"),
    ] {
        if !present { continue; }
        let Some(data) = face.raw_face().table(ttf_parser::Tag::from_bytes(tag)) else {
            // An unsorted sfnt directory may parse but fail raw table lookup.
            sizes.extend(1..=255);
            continue;
        };
        if let Some(count) = data.get(4..8) {
            let count = u32::from_be_bytes(count.try_into().unwrap()) as usize;
            sizes.extend(data[8..].chunks(48).take(count).filter_map(|record| record.get(44).copied().map(u16::from)));
        }
    }
    sizes.sort_unstable();
    sizes.dedup();
    sizes
}

impl Eq for Font {}

impl Hash for Font {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl PartialEq for Font {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

pub type GlyphId = u16;
