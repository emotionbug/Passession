use {
    super::{
        font::Font,
        intern::Intern,
        shaper::{ShapeParams, ShapedText, Shaper},
        substr::Substr,
    },
    std::{
        cell::RefCell,
        hash::{Hash, Hasher},
        rc::Rc,
    },
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FontFamilyId(u64);

impl From<u64> for FontFamilyId {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<&str> for FontFamilyId {
    fn from(value: &str) -> Self {
        Self(value.intern().as_ptr() as u64)
    }
}

#[derive(Debug)]
pub struct FontFamily {
    id: FontFamilyId,
    shaper: Rc<RefCell<Shaper>>,
    fonts: Rc<[Rc<Font>]>,
    fallback_requests: Rc<RefCell<Option<std::sync::Arc<super::fallback::FallbackRequests>>>>,
}

impl FontFamily {
    pub fn new(
        id: FontFamilyId,
        shaper: Rc<RefCell<Shaper>>,
        fonts: Rc<[Rc<Font>]>,
        fallback_requests: Rc<RefCell<Option<std::sync::Arc<super::fallback::FallbackRequests>>>>,
    ) -> Self {
        Self { id, shaper, fonts, fallback_requests }
    }

    pub fn id(&self) -> FontFamilyId {
        self.id
    }

    pub fn get_or_shape(&self, text: Substr) -> Rc<ShapedText> {
        let shaped = self.shaper.borrow_mut().get_or_shape(ShapeParams {
            text,
            fonts: self.fonts.clone(),
        });
        self.report_missing(&shaped);
        shaped
    }

    pub(super) async fn shape_for_layout(
        &self, text: Substr, budget: &super::async_layout::Budget,
    ) -> Rc<ShapedText> {
        if !budget.cooperative() || text.len() <= 1024 { return self.get_or_shape(text); }
        let shaped = Shaper::shape_cooperative(&self.shaper, ShapeParams {
            text, fonts: self.fonts.clone(),
        }, budget).await;
        self.report_missing(&shaped);
        shaped
    }

    fn report_missing(&self, shaped: &ShapedText) {
        use unicode_segmentation::UnicodeSegmentation;
        if !shaped.has_missing_glyphs { return; }
        if let Some(requests) = &*self.fallback_requests.borrow() {
            let mut discovery = shaped.discovery.borrow_mut();
            if !discovery.as_ref().is_some_and(|seen| seen.current(self.id, requests)) {
                // Multiple missing marks can share one arbitrarily long cluster.
                let mut previous = None;
                let characters = shaped.glyphs.iter().filter(|glyph| glyph.id == 0)
                    .filter(|glyph| previous.replace(glyph.cluster) != Some(glyph.cluster))
                    .filter_map(|glyph| shaped.text[glyph.cluster..].graphemes(true).next())
                    .flat_map(str::chars);
                *discovery = Some(requests.discover(self.id, characters));
            }
        }
    }

    pub fn fonts(&self) -> &[Rc<Font>] {
        &self.fonts
    }
}

impl Eq for FontFamily {}

impl Hash for FontFamily {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl PartialEq for FontFamily {
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}
