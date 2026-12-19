use {
    super::{
        geom::{Point, Size},
        glyph_outline::GlyphOutline,
        image::{Subimage, SubimageMut, R},
    },
    sdfer::{esdt, esdt::Params, Image2d, Unorm8},
    std::fmt,
};

pub struct Sdfer {
    settings: Settings,
    reusable_buffers: Option<esdt::ReusableBuffers>,
    rasterizer: Option<ab_glyph_rasterizer::Rasterizer>,
    coverage: Vec<Unorm8>,
}

impl Sdfer {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            reusable_buffers: None,
            rasterizer: None,
            coverage: Vec::new(),
        }
    }

    pub fn settings(&self) -> Settings {
        self.settings
    }

    pub fn coverage_to_sdf(&mut self, coverage: &Subimage<'_, R>, output: &mut SubimageMut<'_, R>) {
        let size = coverage.size();
        self.coverage.clear();
        self.coverage.reserve(size.width * size.height);
        for y in 0..size.height {
            for x in 0..size.width {
                self.coverage.push(Unorm8::from_bits(coverage[Point::new(x, y)].r()));
            }
        }
        Self::write_sdf(&self.transform(size), output);
    }

    pub(super) fn outline_to_sdf(
        &mut self,
        outline: &GlyphOutline,
        dpxs_per_em: f32,
        size: Size<usize>,
    ) -> Image2d<Unorm8> {
        if let Some(rasterizer) = &mut self.rasterizer {
            rasterizer.reset(size.width, size.height);
        }
        let rasterizer = self.rasterizer.get_or_insert_with(|| {
            ab_glyph_rasterizer::Rasterizer::new(size.width, size.height)
        });
        // ab_glyph visits every pixel. Emit straight into sdfer's mutable
        // input, without a second flipped coverage image or a conversion pass.
        self.coverage.resize(size.width * size.height, Unorm8::MIN);
        outline.rasterize_with(dpxs_per_em, rasterizer, |x, y, value| {
            self.coverage[y * size.width + x] = Unorm8::from_bits(value);
        });
        self.transform(size)
    }

    fn transform(&mut self, size: Size<usize>) -> Image2d<Unorm8> {
        let mut coverage = Image2d::from_storage(size.width, size.height, self.coverage.as_mut_slice());
        let (sdf, reusable_buffers) = esdt::glyph_to_sdf(
            &mut coverage,
            Params {
                pad: self.settings.padding,
                radius: self.settings.radius,
                cutoff: self.settings.cutoff,
                ..Params::default()
            },
            self.reusable_buffers.take(),
        );
        self.reusable_buffers = Some(reusable_buffers);
        sdf
    }

    pub(super) fn write_sdf(sdf: &Image2d<Unorm8>, output: &mut SubimageMut<'_, R>) {
        assert_eq!(output.size(), Size::new(sdf.width(), sdf.height()));
        for y in 0..sdf.height() {
            for (x, pixel) in output.row_mut(y).iter_mut().enumerate() {
                *pixel = R::new(sdf[(x, y)].to_bits());
            }
        }
    }
}

impl fmt::Debug for Sdfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sdfer").finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub padding: usize,
    pub radius: f32,
    pub cutoff: f32,
}
