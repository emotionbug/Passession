use {
    super::{
        geom::{Point, Rect, Size},
        image::{Bgra, SubimageMut},
    },
    rustybuzz::ttf_parser,
};

pub(super) const COLOR_PADDING: usize = 2;

#[derive(Clone, Copy, Debug)]
pub(super) struct RasterMetrics {
    pub origin_in_dpxs: Point<f32>,
    pub pixels_per_em: u16,
    pub size: Size<usize>,
}

#[derive(Clone, Debug)]
pub struct GlyphRasterImage<'a> {
    metrics: RasterMetrics,
    format: Format,
    data: &'a [u8],
}

impl<'a> GlyphRasterImage<'a> {
    pub fn from_raster_glyph_image(image: ttf_parser::RasterGlyphImage<'a>) -> Option<Self> {
        let format = Format::from_raster_image_format(image.format)?;
        // Bitmap table dimensions need not match the PNG. Read the fixed IHDR
        // fields without constructing a decoder or scanning palette chunks.
        let size = match format {
            Format::Png => {
                let header = image.data.get(..24)?;
                if &header[..16] != b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR" { return None; }
                let width = u32::from_be_bytes(header[16..20].try_into().unwrap());
                let height = u32::from_be_bytes(header[20..24].try_into().unwrap());
                if !(1..=0x7fff_ffff).contains(&width) || !(1..=0x7fff_ffff).contains(&height) {
                    return None;
                }
                Size::new(width as usize, height as usize)
            }
        };
        Some(Self {
            metrics: RasterMetrics {
                origin_in_dpxs: Point::new(image.x as f32, image.y as f32),
                pixels_per_em: image.pixels_per_em,
                size,
            },
            format,
            data: image.data,
        })
    }

    pub(super) fn metrics(&self) -> RasterMetrics {
        self.metrics
    }

    pub fn origin_in_dpxs(&self) -> Point<f32> {
        self.metrics.origin_in_dpxs
    }

    pub fn size_in_dpxs(&self) -> Size<f32> {
        let size = self.decode_size();
        Size::new(size.width as f32, size.height as f32)
    }

    pub fn bounds_in_dpxs(&self) -> Rect<f32> {
        Rect::new(self.origin_in_dpxs(), self.size_in_dpxs())
    }

    pub fn dpxs_per_em(&self) -> f32 {
        self.metrics.pixels_per_em as f32
    }

    pub fn decode_size(&self) -> Size<usize> {
        self.metrics.size
    }

    pub fn decode(&self, image: &mut SubimageMut<Bgra>) {
        self.decode_with_buffer(image, &mut Vec::new());
    }

    pub(super) fn decode_with_buffer(&self, image: &mut SubimageMut<Bgra>, buffer: &mut Vec<u8>) {
        match self.format {
            Format::Png => {
                if let Err(error) = self.decode_png(image, buffer) {
                    makepad_platform::error!("invalid glyph PNG: {error}");
                }
            }
        }
    }

    fn decode_png(
        &self, image: &mut SubimageMut<Bgra>, buffer: &mut Vec<u8>,
    ) -> Result<(), png::DecodingError> {
        // Let the decoder validate and expand all palette depths and tRNS.
        // A bad bitmap must not terminate the worker processing other faces.
        let mut decoder = png::Decoder::new(std::io::Cursor::new(self.data));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info()?;
        buffer.resize(reader.output_buffer_size().ok_or(png::DecodingError::LimitsExceeded)?, 0);
        let info = reader.next_frame(buffer)?;
        let channels = info.color_type.samples();
        for (y, row) in buffer[..info.buffer_size()].chunks_exact(info.line_size).enumerate() {
            for (x, pixel) in row.chunks_exact(channels).enumerate() {
                image[Point::new(x, y)] = match pixel {
                    &[r, g, b, a] => Bgra::new(b, g, r, a),
                    &[r, g, b] => Bgra::new(b, g, r, 255),
                    &[v, a] => Bgra::new(v, v, v, a),
                    &[v] => Bgra::new(v, v, v, 255),
                    _ => unreachable!(),
                };
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Format {
    Png,
}

impl Format {
    pub fn from_raster_image_format(format: ttf_parser::RasterImageFormat) -> Option<Self> {
        match format {
            ttf_parser::RasterImageFormat::PNG => Some(Self::Png),
            _ => None,
        }
    }
}
