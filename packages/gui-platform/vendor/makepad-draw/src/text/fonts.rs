use {
    super::{
        async_layout::{FontCatalog, Service},
        font::FontId,
        font_atlas::FontAtlas,
        font_family::FontFamilyId,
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
    needs_prepare_atlases: bool,
    placeholder: Texture,
    grayscale_textures: Vec<Option<Texture>>,
    color_textures: Vec<Option<Texture>>,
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
            needs_prepare_atlases: false,
            placeholder: cx.null_texture(),
            grayscale_textures: Vec::new(),
            color_textures: Vec::new(),
        }
    }

    pub fn atlas_textures(&self) -> impl Iterator<Item = &Texture> {
        self.grayscale_textures.iter().chain(&self.color_textures).flatten()
    }

    pub fn rasterizer(&self) -> &Rc<RefCell<Rasterizer>> {
        self.layouter.rasterizer()
    }

    pub fn grayscale_texture(&mut self, cx: &mut Cx, page: usize) -> &Texture {
        let Some(size) = self.rasterizer().borrow().grayscale_atlas().page_size(page) else {
            return &self.placeholder;
        };
        if page >= self.grayscale_textures.len() {
            self.grayscale_textures.resize_with(page + 1, || None);
        }
        if self.grayscale_textures[page].is_none() {
            self.grayscale_textures[page] = Some(Texture::new_with_format(cx, TextureFormat::VecRu8 {
                width: size.width, height: size.height, data: None,
                unpack_row_length: None, updated: TextureUpdated::Empty,
            }));
        }
        self.grayscale_textures[page].as_ref().unwrap()
    }

    pub fn color_texture(&mut self, cx: &mut Cx, page: usize) -> &Texture {
        let Some(size) = self.rasterizer().borrow().color_atlas().page_size(page) else {
            return &self.placeholder;
        };
        if page >= self.color_textures.len() {
            self.color_textures.resize_with(page + 1, || None);
        }
        if self.color_textures[page].is_none() {
            self.color_textures[page] = Some(Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 {
                width: size.width, height: size.height, data: None, updated: TextureUpdated::Empty,
            }));
        }
        self.color_textures[page].as_ref().unwrap()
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
        assert!(!self.needs_prepare_atlases);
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
        let color_pages = rasterizer.color_atlas().page_count();
        let grayscale_pages = rasterizer.grayscale_atlas().page_count();
        drop(rasterizer);
        // Bitmap strikes have no outstanding jobs. Hand them off while the
        // remaining outline workers are still producing pixels.
        for page in 0..color_pages {
            if !self.rasterizer().borrow().color_atlas().has_page(page) {
                continue;
            }
            self.color_texture(cx, page);
            let mut rasterizer = self.layouter.rasterizer().borrow_mut();
            let atlas = rasterizer.color_atlas_mut();
            let dirty_rect = atlas.take_dirty_image(page).bounds();
            let pixels: Vec<u32> = unsafe { mem::transmute(atlas.replace_pixels(page, Vec::new())) };
            self.color_textures[page].as_ref().unwrap().append_atlas_u32(cx, pixels, RectUsize::new(
                PointUsize::new(dirty_rect.origin.x, dirty_rect.origin.y),
                SizeUsize::new(dirty_rect.size.width, dirty_rect.size.height),
            ));
        }
        for page in 0..grayscale_pages {
            if !self.rasterizer().borrow().grayscale_atlas().has_page(page) {
                continue;
            }
            self.grayscale_texture(cx, page);
            let mut rasterizer = self.layouter.rasterizer().borrow_mut();
            // The first mutable borrow drains every outstanding reservation.
            let atlas = rasterizer.grayscale_atlas_mut();
            let dirty_rect = atlas.take_dirty_image(page).bounds();
            let pixels: Vec<u8> = unsafe { mem::transmute(atlas.replace_pixels(page, Vec::new())) };
            self.grayscale_textures[page].as_ref().unwrap().append_atlas_u8(cx, pixels, RectUsize::new(
                PointUsize::new(dirty_rect.origin.x, dirty_rect.origin.y),
                SizeUsize::new(dirty_rect.size.width, dirty_rect.size.height),
            ));
        }
        self.needs_prepare_atlases = true;
    }

    pub fn prepare_atlases_if_needed(&mut self, cx: &mut Cx) {
        if !self.needs_prepare_atlases {
            return;
        }
        let mut rasterizer = self.layouter.rasterizer().borrow_mut();
        // R and Bgra are transparent wrappers around the renderer's u8/u32.
        restore_pages(rasterizer.grayscale_atlas_mut(), &mut self.grayscale_textures, |texture| {
            unsafe { mem::transmute(texture.take_vec_u8(cx)) }
        });
        restore_pages(rasterizer.color_atlas_mut(), &mut self.color_textures, |texture| {
            unsafe { mem::transmute(texture.take_vec_u32(cx)) }
        });
        self.needs_prepare_atlases = false;
    }
}

fn restore_pages<T: Clone + Default>(
    atlas: &mut FontAtlas<T>,
    textures: &mut Vec<Option<Texture>>,
    mut take: impl FnMut(&Texture) -> Vec<T>,
) {
    // Retained draw calls own their sampled textures. Only recycle slots
    // without a reader, including page zero; invalidate all retired keys once.
    let mut retired = false;
    for (page, slot) in textures.iter_mut().enumerate() {
        let Some(texture) = slot.as_ref() else { continue };
        let pixels = take(texture);
        if texture.is_unique() {
            *slot = None;
            retired = true;
        } else {
            unsafe { atlas.replace_pixels(page, pixels); }
        }
    }
    if retired {
        atlas.retain_pages(|page| textures[page].is_some());
        textures.truncate(atlas.page_count());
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
    fn placeholder_never_owns_atlas_pixels_and_reused_pages_upload_as_new_textures() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fonts = Fonts::new(&mut cx, layouter::Settings::default());
        let placeholder = fonts.color_texture(&mut cx, 0).clone();
        assert_eq!(placeholder, cx.null_texture());
        assert_eq!(fonts.grayscale_texture(&mut cx, 0), &placeholder);
        fonts.prepare_textures(&mut cx);
        assert_eq!(fonts.atlas_textures().count(), 0);
        fonts.prepare_atlases_if_needed(&mut cx);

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
        fonts.prepare_atlases_if_needed(&mut cx);

        let mut old_color_id = None;
        for value in [63, 125] {
            {
                let mut rasterizer = fonts.rasterizer().borrow_mut();
                assert_eq!(rasterizer.grayscale_atlas().image(0)[Point::new(0, 0)], R::new(41));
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
            assert!(!updated.is_empty());
            drop(color);
            fonts.prepare_atlases_if_needed(&mut cx);
            assert_eq!(fonts.color_texture(&mut cx, 0), &placeholder);
        }
        drop(retained);
        fonts.prepare_textures(&mut cx);
        fonts.prepare_atlases_if_needed(&mut cx);
        assert_eq!(fonts.atlas_textures().count(), 0);
        assert_eq!(fonts.rasterizer().borrow().grayscale_atlas().page_count(), 0);
    }
}
