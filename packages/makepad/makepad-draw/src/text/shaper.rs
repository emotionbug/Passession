use {
    super::{
        async_layout::{immediate, Budget},
        cache::{vec_bytes, TextCache, RC_HEADER_BYTES},
        font::{Font, GlyphId},
        geom::Size,
        slice::SliceExt,
        substr::Substr,
    },
    rustybuzz::{Direction, GlyphBuffer, Language, Script, ShapePlan, UnicodeBuffer},
    std::{
        cell::RefCell,
        collections::VecDeque,
        fmt, mem,
        rc::{Rc, Weak},
    },
    unicode_segmentation::UnicodeSegmentation,
};

const SHAPE_CACHE_BYTES: usize = 8 * 1024 * 1024;
const MAX_REUSABLE_GLYPHS: usize = 16 * 1024;

// Line fitting shapes many different prefixes with the same OpenType rules.
// Keep this bounded across all faces, without retaining a replaced font.
struct Plan {
    font: Weak<Font>,
    direction: Direction,
    script: Script,
    language: Option<Language>,
    compiled: ShapePlan,
}

impl fmt::Debug for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Plan").field(&self.direction).field(&self.script).finish()
    }
}

#[derive(Debug)]
pub struct Shaper {
    reusable_unicode_buffer: UnicodeBuffer,
    plans: VecDeque<Plan>,
    cache: TextCache<(ShapeParams, usize), ShapedText>,
}

impl Shaper {
    pub fn new(settings: Settings) -> Self {
        Self {
            reusable_unicode_buffer: UnicodeBuffer::new(),
            plans: VecDeque::new(),
            cache: TextCache::new(settings.cache_size, SHAPE_CACHE_BYTES),
        }
    }

    pub(super) fn cached_bytes(&self) -> usize {
        self.cache.bytes()
    }

    pub fn get_or_shape(&mut self, params: ShapeParams) -> Rc<ShapedText> {
        self.shape_run((params, 0), None)
    }

    // Giant unwrapped lines still require one authoritative OpenType call.
    // Prepare its cluster buffer and extract its glyphs in cancellable pieces.
    // No shaper/plan borrow survives a yield to another owner's coroutine.
    pub(super) async fn shape_cooperative(
        shaper: &RefCell<Self>, params: ShapeParams, budget: &Budget,
    ) -> Rc<ShapedText> {
        if params.fonts.is_empty() {
            return shaper.borrow_mut().get_or_shape(params);
        }
        let key = (params, 0);
        let buffer = {
            let mut shaper = shaper.borrow_mut();
            if let Some(result) = shaper.lookup(&key) { return result; }
            mem::take(&mut shaper.reusable_unicode_buffer)
        };
        let mut glyphs = Vec::new();
        let font = &key.0.fonts[0];
        let buffer = Self::shape_step(
            &key.0.text, font, &mut glyphs, buffer,
            |buffer| shaper.borrow_mut().shape_buffer(font, buffer), budget,
        ).await;
        let mut shaper = shaper.borrow_mut();
        if key.0.text.len() <= MAX_REUSABLE_GLYPHS && glyphs.len() <= MAX_REUSABLE_GLYPHS {
            shaper.reusable_unicode_buffer = buffer;
        }
        // Another owner could have filled this key while this task yielded.
        shaper.shape_run(key, Some(glyphs))
    }

    fn lookup(&self, key: &(ShapeParams, usize)) -> Option<Rc<ShapedText>> {
        let key_bytes = 2 * RC_HEADER_BYTES + mem::size_of_val(key.0.fonts.as_ref());
        if !self.cache.accepts(key_bytes + key.0.text.len()) { return None; }
        self.cache.get(key)
    }

    // A prefix and its neighbours often contain the exact same fallback
    // runs. Share those results within the normal count and byte limits.
    fn shape_run(&mut self, mut key: (ShapeParams, usize), prepared: Option<Vec<ShapedGlyph>>) -> Rc<ShapedText> {
        if let Some(result) = self.lookup(&key) { return result; }
        let key_bytes = 2 * RC_HEADER_BYTES + mem::size_of_val(key.0.fonts.as_ref());
        let (params, first) = &mut key;
        let glyphs = self.shape_recursive(params, *first, prepared);
        let bytes = key_bytes + vec_bytes(&glyphs);
        if self.cache.accepts(bytes + params.text.len()) {
            params.text.compact_for_shaping();
        }
        let bytes = bytes + params.text.parent().len();
        let result = Rc::new(ShapedText {
            text: params.text.clone(),
            width_in_ems: glyphs.iter().map(|glyph| glyph.advance_in_ems).sum(),
            has_tabs: glyphs.iter().any(|glyph| glyph.is_tab),
            has_missing_glyphs: glyphs.iter().any(|glyph| glyph.id == 0),
            discovery: Default::default(),
            glyphs,
        });
        self.cache.insert(key, &result, bytes);
        result
    }

    fn shape_recursive(
        &mut self, params: &ShapeParams, mut first: usize, mut prepared: Option<Vec<ShapedGlyph>>,
    ) -> Vec<ShapedGlyph> {
        let text = &params.text;
        let mut glyphs = Vec::new();
        while let Some(font) = params.fonts.get(first) {
            if let Some(first_face) = prepared.take() {
                glyphs = first_face;
            } else {
                let buffer = mem::take(&mut self.reusable_unicode_buffer);
                self.reusable_unicode_buffer = immediate(Self::shape_step(
                    text, font, &mut glyphs, buffer, |buffer| self.shape_buffer(font, buffer),
                    &Budget::unlimited(),
                ));
            }
            first += 1;
            if first == params.fonts.len() || !glyphs.iter().any(|g| g.id == 0) {
                return glyphs;
            }
            // Reuse the allocation for a face with no coverage. A cluster
            // containing both a base and a missing mark must fall back as one.
            if glyphs.chunk_by(|a, b| a.cluster == b.cluster)
                .any(|cluster| cluster.iter().all(|g| g.id != 0))
            {
                break;
            }
            glyphs.clear();
        }
        let mut out_glyphs = Vec::with_capacity(glyphs.len());
        let mut glyph_groups = glyphs
            .group_by(|glyph_0, glyph_1| glyph_0.cluster == glyph_1.cluster)
            .peekable();
        while let Some(glyph_group) = glyph_groups.next() {
            if glyph_group.iter().any(|glyph| glyph.id == 0) {
                let missing_start = glyph_group[0].cluster;
                while glyph_groups.peek().map_or(false, |glyph_group| {
                    glyph_group.iter().any(|glyph| glyph.id == 0)
                }) {
                    glyph_groups.next();
                }
                let missing_end = glyph_groups
                    .peek()
                    .map_or(text.len(), |next_glyph_group| next_glyph_group[0].cluster);
                let fallback = self.shape_run((
                    ShapeParams {
                        text: text.substr(missing_start..missing_end),
                        fonts: params.fonts.clone(),
                    },
                    first,
                ), None);
                out_glyphs.extend(fallback.glyphs.iter().cloned().map(|mut glyph| {
                    glyph.cluster += missing_start;
                    glyph
                }));
            } else {
                out_glyphs.extend(glyph_group.iter().cloned());
            }
        }
        out_glyphs
    }

    fn plan(&mut self, font: &Rc<Font>, buffer: &UnicodeBuffer) -> &ShapePlan {
        const LIMIT: usize = 16;
        let direction = buffer.direction();
        let script = buffer.script();
        let language = buffer.language();
        if let Some(i) = self.plans.iter().position(|p| {
            p.font.as_ptr() == Rc::as_ptr(font) && p.direction == direction
                && p.script == script && p.language == language
        }) {
            self.plans.swap(0, i);
        } else {
            // guess_segment_properties leaves script unset for punctuation
            // and digits. Match rustybuzz::shape, including this distinction.
            let tag = (script != rustybuzz::script::UNKNOWN).then_some(script);
            let compiled = ShapePlan::new(font.rustybuzz_face(), direction, tag, language.as_ref(), &[]);
            if self.plans.len() == LIMIT {
                self.plans.pop_back();
            }
            self.plans.push_front(Plan {
                font: Rc::downgrade(font), direction, script, language, compiled,
            });
        }
        &self.plans[0].compiled
    }

    fn shape_buffer(&mut self, font: &Rc<Font>, mut buffer: UnicodeBuffer) -> GlyphBuffer {
        buffer.guess_segment_properties();
        let plan = self.plan(font, &buffer);
        rustybuzz::shape_with_plan(font.rustybuzz_face(), plan, buffer)
    }

    async fn shape_step(
        text: &str, font: &Rc<Font>, out_glyphs: &mut Vec<ShapedGlyph>,
        mut unicode_buffer: UnicodeBuffer, shape: impl FnOnce(UnicodeBuffer) -> GlyphBuffer,
        budget: &Budget,
    ) -> UnicodeBuffer {
        let mut has_controls = false;
        let mut checkpoint = 0;
        for (cluster, grapheme) in text.grapheme_indices(true) {
            if cluster >= checkpoint {
                budget.spend((text.len() - cluster).min(512)).await;
                checkpoint = cluster + 512;
            }
            for char in grapheme.chars() {
                // No font draws a control character: shaped as itself it becomes `.notdef`
                // in every font of the family. It takes the blank space glyph instead and
                // keeps its own cluster, so byte-indexed selection, copy and find are unchanged.
                has_controls |= char.is_control();
                unicode_buffer.add(if char.is_control() { ' ' } else { char }, cluster as u32);
            }
        }
        budget.spend(text.len()).await;
        let glyph_buffer = shape(unicode_buffer);
        let shaped_glyph = |glyph_info: &rustybuzz::GlyphInfo, glyph_position: &rustybuzz::GlyphPosition| {
            let cluster = glyph_info.cluster as usize;
            let control = if has_controls {
                text[cluster..].chars().next().filter(|char| char.is_control())
            } else {
                None
            };
            // A TAB keeps the space advance as its tab-stop unit (see `advance_in_ems_at`);
            // every other control (CR of CRLF, form feed, ESC, ...) is zero-width.
            let scale = if matches!(control, Some(char) if char != '\t') { 0.0 } else { 1.0 };
            ShapedGlyph {
                font: font.clone(),
                id: glyph_info.glyph_id as u16,
                cluster,
                advance_in_ems: scale * glyph_position.x_advance as f32 / font.units_per_em(),
                // Font coordinates point up; layout and paint coordinates point down.
                offset_in_ems: Size::new(
                    scale * glyph_position.x_offset as f32,
                    -scale * glyph_position.y_offset as f32,
                ) / font.units_per_em(),
                is_tab: control == Some('\t'),
            }
        };
        out_glyphs.reserve(glyph_buffer.glyph_infos().len());
        for (infos, positions) in glyph_buffer.glyph_infos().chunks(512)
            .zip(glyph_buffer.glyph_positions().chunks(512))
        {
            budget.spend(infos.len()).await;
            out_glyphs.extend(infos.iter().zip(positions).map(|(info, pos)| shaped_glyph(info, pos)));
        }

        // The current line fitter consumes logical cluster order. Keep the real
        // shaped glyphs (including contextual RTL forms), not replacement boxes.
        // Paragraph bidi reordering remains a separate layout responsibility.
        let glyphs = out_glyphs.as_mut_slice();
        if glyphs.windows(2).any(|pair| pair[0].cluster > pair[1].cluster) {
            glyphs.reverse();
            for cluster in glyphs.chunk_by_mut(|a, b| a.cluster == b.cluster) {
                cluster.reverse();
            }
        }

        // Don't retain a giant one-off in the scratch buffers either.
        if text.len() <= MAX_REUSABLE_GLYPHS && glyphs.len() <= MAX_REUSABLE_GLYPHS {
            glyph_buffer.clear()
        } else {
            UnicodeBuffer::new()
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub cache_size: usize,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ShapeParams {
    pub text: Substr,
    pub fonts: Rc<[Rc<Font>]>,
}

#[derive(Clone, Debug)]
pub struct ShapedText {
    pub text: Substr,
    /// Sum of the shaped advances: every TAB counts as one space. Use
    /// [`ShapedText::width_in_lpxs_at`] for the width in a row.
    pub width_in_ems: f32,
    pub has_tabs: bool,
    pub has_missing_glyphs: bool,
    pub(super) discovery: std::cell::RefCell<Option<super::fallback::Discovery>>,
    pub glyphs: Vec<ShapedGlyph>,
}

impl ShapedText {
    /// Width of the text when it starts `x_in_lpxs` into its row.
    pub fn width_in_lpxs_at(&self, x_in_lpxs: f32, font_size_in_lpxs: f32) -> f32 {
        if !self.has_tabs {
            return self.width_in_ems * font_size_in_lpxs;
        }
        self.glyphs.iter().fold(x_in_lpxs, |x, glyph| {
            x + glyph.advance_in_ems_at(x, font_size_in_lpxs) * font_size_in_lpxs
        }) - x_in_lpxs
    }
}

#[derive(Clone, Debug)]
pub struct ShapedGlyph {
    pub font: Rc<Font>,
    pub id: GlyphId,
    pub cluster: usize,
    pub advance_in_ems: f32,
    pub offset_in_ems: Size<f32>,
    /// A TAB: the blank space glyph, whose advance in a row is the distance to the next stop.
    pub is_tab: bool,
}

impl ShapedGlyph {
    /// Advance of the glyph when its origin is `x_in_lpxs` into its row. A TAB reaches the
    /// next multiple of [`TAB_STOP_IN_SPACES`] space advances, so text after it lines up in
    /// columns whatever precedes it; any other glyph keeps its shaped advance.
    pub fn advance_in_ems_at(&self, x_in_lpxs: f32, font_size_in_lpxs: f32) -> f32 {
        let stop_in_lpxs = TAB_STOP_IN_SPACES * self.advance_in_ems * font_size_in_lpxs;
        if !self.is_tab || stop_in_lpxs <= 0.0 {
            return self.advance_in_ems;
        }
        // Summed f32 advances can end a hair short of a stop; that TAB belongs to the next one.
        let stop = (x_in_lpxs / stop_in_lpxs + 1.0e-3).floor() + 1.0;
        (stop * stop_in_lpxs - x_in_lpxs) / font_size_in_lpxs
    }
}

/// Tab stops repeat every this many space advances.
pub const TAB_STOP_IN_SPACES: f32 = 4.0;
