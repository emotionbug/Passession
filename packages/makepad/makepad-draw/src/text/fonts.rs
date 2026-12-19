use {
    super::{
        async_layout::{FontCatalog, Service},
        font::FontId,
        font_atlas::FontAtlas,
        font_family::FontFamilyId,
        image::{Bgra, R},
        layouter::{self, LaidoutText, LayoutParams, Layouter},
        loader::{FontDefinition, FontFamilyDefinition},
        rasterizer::Rasterizer,
    },
    makepad_platform::*,
    std::{cell::RefCell, mem, rc::Rc, sync::Arc},
};

#[derive(Debug)]
pub struct Fonts {
    layouter: Layouter,
    pub(super) catalog: Arc<FontCatalog>,
    pub(super) async_service: Option<Arc<Service>>,
    pub(super) settings: layouter::Settings,
    pub(super) trace_layout: bool,
    placeholder: Texture,
    grayscale_textures: AtlasTextures,
    color_textures: AtlasTextures,
}

#[derive(Debug, Default)]
struct AtlasTextures {
    pages: Vec<Option<Texture>>,
    candidates: Rc<RefCell<Vec<usize>>>,
}

impl AtlasTextures {
    fn get_or_create(&mut self, cx: &mut Cx, page: usize, format: impl FnOnce() -> TextureFormat) -> &Texture {
        if page >= self.pages.len() { self.pages.resize_with(page + 1, || None); }
        self.pages[page].get_or_insert_with(|| {
            let mut texture = Texture::new_with_format(cx, format());
            texture.watch_atlas_readers(page, &self.candidates);
            texture
        })
    }

    fn retire<T: Clone + Default>(&mut self, atlas: &mut FontAtlas<T>) {
        for page in self.candidates.borrow_mut().drain(..) {
            if self.pages[page].as_ref().unwrap().atlas_unused() {
                self.pages[page] = None;
                atlas.release_page(page);
            }
        }
        self.pages.truncate(atlas.page_count());
    }
}

fn grayscale_format(size: super::geom::Size<usize>) -> TextureFormat {
    TextureFormat::VecRu8 {
        width: size.width, height: size.height, data: None,
        unpack_row_length: None, updated: TextureUpdated::Empty,
    }
}

fn color_format(size: super::geom::Size<usize>) -> TextureFormat {
    TextureFormat::VecBGRAu8_32 {
        width: size.width, height: size.height, data: None, updated: TextureUpdated::Empty,
    }
}

// The image types are repr(transparent) wrappers around the texture pixels.
fn grayscale_pixels<'a>(texture: &Texture, cx: &'a mut Cx) -> &'a mut [R] {
    unsafe { mem::transmute(texture.atlas_u8_mut(cx)) }
}

fn color_pixels<'a>(texture: &Texture, cx: &'a mut Cx) -> &'a mut [Bgra] {
    unsafe { mem::transmute(texture.atlas_u32_mut(cx)) }
}

impl Fonts {
    pub fn new(cx: &mut Cx, settings: layouter::Settings) -> Self {
        super::async_layout::enable_deferred_layout_drop();
        let layouter = Layouter::new(settings);
        Self {
            layouter,
            catalog: Arc::new(FontCatalog::default()),
            async_service: None,
            trace_layout: !cfg!(target_arch = "wasm32") && cx.frame_trace_enabled(),
            settings,
            placeholder: cx.null_texture(),
            grayscale_textures: AtlasTextures::default(),
            color_textures: AtlasTextures::default(),
        }
    }

    pub fn atlas_textures(&self) -> impl Iterator<Item = &Texture> {
        self.grayscale_textures.pages.iter().chain(&self.color_textures.pages).flatten()
    }

    pub fn rasterizer(&self) -> &Rc<RefCell<Rasterizer>> {
        self.layouter.rasterizer()
    }

    pub fn grayscale_texture(&mut self, cx: &mut Cx, page: usize) -> &Texture {
        let Some(size) = self.rasterizer().borrow().grayscale_atlas().page_size(page) else {
            return &self.placeholder;
        };
        self.grayscale_textures.get_or_create(cx, page, || grayscale_format(size))
    }

    pub fn color_texture(&mut self, cx: &mut Cx, page: usize) -> &Texture {
        let Some(size) = self.rasterizer().borrow().color_atlas().page_size(page) else {
            return &self.placeholder;
        };
        self.color_textures.get_or_create(cx, page, || color_format(size))
    }

    pub(super) fn grayscale_pixels<'a>(&self, cx: &'a mut Cx, page: usize) -> &'a mut [R] {
        grayscale_pixels(self.grayscale_textures.pages[page].as_ref().unwrap(), cx)
    }

    pub(super) fn color_pixels<'a>(&self, cx: &'a mut Cx, page: usize) -> &'a mut [Bgra] {
        color_pixels(self.color_textures.pages[page].as_ref().unwrap(), cx)
    }

    pub fn is_font_family_known(&self, id: FontFamilyId) -> bool {
        self.layouter.is_font_family_known(id)
    }

    pub fn is_font_known(&self, id: FontId) -> bool {
        self.layouter.is_font_known(id)
    }

    pub fn define_font_family(&mut self, id: FontFamilyId, definition: FontFamilyDefinition) {
        let catalog = Arc::make_mut(&mut self.catalog);
        catalog.revision += 1;
        if let Some(service) = &self.async_service { service.invalidate_catalog(catalog.revision); }
        catalog.families.insert(id, definition.clone());
        self.layouter.define_font_family(id, definition);
    }

    pub fn set_fallback_requests(&mut self, requests: Arc<super::fallback::FallbackRequests>) {
        let catalog = Arc::make_mut(&mut self.catalog);
        catalog.revision += 1;
        if let Some(service) = &self.async_service { service.invalidate_catalog(catalog.revision); }
        catalog.fallback_requests = Some(requests.clone());
        self.layouter.set_fallback_requests(Some(requests));
    }

    /// Replaces the font list of an existing (or new) family at runtime. The
    /// UI layouter drops the family and its layout cache; the catalog revision
    /// advances so asynchronous layouts requested against the old list are not
    /// published and the worker rebuilds the family for the next request.
    /// Callers redraw afterwards; retained `Rc<LaidoutText>` values outside
    /// the layouter keep the old fonts until they are laid out again.
    pub fn redefine_font_family(&mut self, id: FontFamilyId, definition: FontFamilyDefinition) {
        let catalog = Arc::make_mut(&mut self.catalog);
        catalog.revision += 1;
        if let Some(service) = &self.async_service { service.invalidate_catalog(catalog.revision); }
        catalog.families.insert(id, definition.clone());
        self.layouter.redefine_font_family(id, definition);
    }

    /// Changes whenever font definitions or family membership change. Retained
    /// layouts must include this revision in their cache identity.
    pub fn revision(&self) -> u64 {
        self.catalog.revision
    }

    /// The current font list of a family, as last defined or redefined.
    pub fn font_family_definition(&self, id: FontFamilyId) -> Option<&FontFamilyDefinition> {
        self.catalog.families.get(&id)
    }

    /// Loads a defined font on the UI layouter (e.g. to read its metrics).
    /// `None` when the font is undefined or its face does not parse.
    pub fn get_or_load_font(&mut self, id: FontId) -> Option<Rc<super::font::Font>> {
        self.layouter.try_load_font(id)
    }

    pub fn define_font(&mut self, id: FontId, definition: FontDefinition) {
        let catalog = Arc::make_mut(&mut self.catalog);
        catalog.revision += 1;
        if let Some(service) = &self.async_service { service.invalidate_catalog(catalog.revision); }
        catalog.fonts.insert(id, definition.clone());
        self.layouter.define_font(id, definition);
    }

    pub fn get_or_layout(&mut self, params: impl LayoutParams) -> Rc<LaidoutText> {
        self.layouter.get_or_layout(params)
    }

    pub(crate) fn layout_editor(
        &mut self, text: Arc<str>, style: layouter::Style, options: layouter::LayoutOptions,
        previous: Option<(Rc<LaidoutText>, layouter::EditorChange)>,
    ) -> Rc<LaidoutText> {
        self.layouter.layout_editor(text, style, options, previous)
    }

    pub(super) fn load_font(&mut self, id: FontId) -> Rc<super::font::Font> {
        self.layouter.load_font(id)
    }

    pub fn prepare_textures(&mut self, cx: &mut Cx) {
        cx.frame_trace_layout(|| {
            let (quanta, cancelled, wait_us, cancelled_us) = self.async_service.as_ref()
                .map_or((0, 0, 0, 0), |service| service.take_metrics());
            (
                mem::take(&mut self.layouter.editor_shaped), mem::take(&mut self.layouter.editor_reused),
                quanta, cancelled, wait_us, cancelled_us,
            )
        });
        let mut rasterizer = self.layouter.rasterizer().borrow_mut();
        cx.frame_trace_text(|| (rasterizer.take_new_glyph_count(), self.layouter.cached_bytes()));
        let atlas = rasterizer.color_atlas_mut();
        while let Some(page) = atlas.next_dirty() {
            let size = atlas.page_size(page).unwrap();
            let texture = self.color_textures.get_or_create(cx, page, || color_format(size));
            let target = &mut *cx;
            let pixels = atlas.publish(page, move || color_pixels(texture, target));
            let (dirty, patches) = atlas.take_updates(page);
            texture.put_atlas_u32(cx, unsafe { mem::transmute(pixels) }, dirty, patches);
        }
        let atlas = rasterizer.grayscale_atlas_mut();
        while let Some(page) = atlas.next_dirty() {
            let size = atlas.page_size(page).unwrap();
            let texture = self.grayscale_textures.get_or_create(cx, page, || grayscale_format(size));
            let target = &mut *cx;
            let pixels = atlas.publish(page, move || grayscale_pixels(texture, target));
            let (dirty, patches) = atlas.take_updates(page);
            texture.put_atlas_u8(cx, unsafe { mem::transmute(pixels) }, dirty, patches);
        }
    }

    pub(crate) fn retire_atlas_pages(&mut self) {
        let mut rasterizer = self.layouter.rasterizer().borrow_mut();
        self.grayscale_textures.retire(rasterizer.grayscale_atlas_mut());
        self.color_textures.retire(rasterizer.color_atlas_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{
        font_atlas::{GlyphImage, GlyphImageKey},
        geom::{Point, Size},
        image::{Bgra, R},
    };

    #[test]
    fn rebind_before_retirement_preserves_pixels_and_staged_explicit_glyphs() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut settings = layouter::Settings::default();
        settings.loader.rasterizer.grayscale_atlas_size = Size::new(8, 8);
        let mut fonts = Fonts::new(&mut cx, settings);
        let add = |fonts: &Fonts, glyph_id, value| {
            let key = GlyphImageKey { font_id: FontId::from(9), glyph_id, size: Size::new(4, 4) };
            let mut rasterizer = fonts.rasterizer().borrow_mut();
            let (_, GlyphImage::Allocated(mut image)) = rasterizer.grayscale_atlas_mut()
                .get_or_allocate_glyph_image(key).unwrap() else { panic!() };
            image[Point::new(0, 0)] = R::new(value);
        };
        add(&fonts, 1, 12);
        let reader = fonts.grayscale_texture(&mut cx, 0).clone();
        fonts.prepare_textures(&mut cx);
        fonts.retire_atlas_pages();
        let id = reader.texture_id();
        drop(reader);
        let rebound = fonts.grayscale_texture(&mut cx, 0).clone();
        fonts.retire_atlas_pages();
        assert_eq!(rebound.texture_id(), id);
        add(&fonts, 2, 34);
        fonts.prepare_textures(&mut cx);
        let TextureFormat::VecRu8 { data: Some(pixels), .. } = rebound.get_format(&cx) else { panic!() };
        assert_eq!((pixels[0], pixels[4]), (12, 34));
        drop(rebound);
        fonts.retire_atlas_pages();
        assert_eq!(fonts.grayscale_texture(&mut cx, 0), &cx.null_texture());
    }

    #[test]
    fn placeholder_never_owns_atlas_pixels_and_reused_pages_upload_as_new_textures() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fonts = Fonts::new(&mut cx, layouter::Settings::default());
        let placeholder = fonts.color_texture(&mut cx, 0).clone();
        assert_eq!(placeholder, cx.null_texture());
        assert_eq!(fonts.grayscale_texture(&mut cx, 0), &placeholder);
        fonts.prepare_textures(&mut cx);
        assert_eq!(fonts.atlas_textures().count(), 0);
        fonts.retire_atlas_pages();

        let key = GlyphImageKey { font_id: FontId::from(9), glyph_id: 5, size: Size::new(3, 3) };
        {
            let mut rasterizer = fonts.rasterizer().borrow_mut();
            let (_, GlyphImage::Allocated(mut image)) = rasterizer.grayscale_atlas_mut()
                .get_or_allocate_glyph_image(key.clone()).unwrap() else { panic!() };
            image[Point::new(0, 0)] = R::new(41);
        }
        let retained = fonts.grayscale_texture(&mut cx, 0).clone();
        assert_ne!(retained, placeholder);
        assert_eq!(fonts.color_texture(&mut cx, 0), &placeholder);
        fonts.prepare_textures(&mut cx);
        let TextureFormat::VecRu8 { data: Some(pixels), width, height, .. } = retained.get_format(&cx) else { panic!() };
        assert_eq!(pixels.len(), width * height);
        assert_eq!(pixels[0], 41);
        fonts.retire_atlas_pages();

        let mut old_color_id = None;
        for value in [63, 125] {
            {
                let mut rasterizer = fonts.rasterizer().borrow_mut();
                let TextureFormat::VecRu8 { data: Some(pixels), .. } = retained.get_format(&cx) else { panic!() };
                assert_eq!(pixels[0], 41);
                let (_, GlyphImage::Allocated(mut image)) = rasterizer.color_atlas_mut()
                    .get_or_allocate_glyph_image(key.clone()).unwrap() else { panic!() };
                image[Point::new(0, 0)] = Bgra { bits: value };
            }
            let color = fonts.color_texture(&mut cx, 0).clone();
            assert_ne!(color, placeholder);
            assert_ne!(Some(color.texture_id()), old_color_id);
            old_color_id = Some(color.texture_id());
            fonts.prepare_textures(&mut cx);
            let TextureFormat::VecBGRAu8_32 { data: Some(pixels), width, height, updated } = color.get_format(&cx) else { panic!() };
            assert_eq!(pixels.len(), width * height);
            assert_eq!(pixels[0], value);
            assert!(matches!(updated, TextureUpdated::Full));
            drop(color);
            fonts.retire_atlas_pages();
            assert_eq!(fonts.color_texture(&mut cx, 0), &placeholder);
        }
        drop(retained);
        fonts.prepare_textures(&mut cx);
        fonts.retire_atlas_pages();
        assert_eq!(fonts.atlas_textures().count(), 0);
        assert_eq!(fonts.rasterizer().borrow().grayscale_atlas().page_count(), 0);
    }
}
