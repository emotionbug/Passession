//! Image-space geometry shared by the live composer preview and the blob worker.

use ::image::{ImageDecoder, ImageReader, Pixel, Rgba, RgbaImage};
use makepad_widgets::{DVec2, Rect, dvec2};
use std::io::Cursor;

// Mark colours belong to the outgoing picture, not to the current UI theme.
pub(super) const INK: [u8; 4] = [238, 48, 68, 255];
pub(super) const BORDER: [u8; 4] = [236, 139, 0, 255];
pub(super) const HIGHLIGHT: [u8; 4] = [255, 205, 0, 72];

/// Positions are fractions of the displayed image, never the surrounding letterbox.
#[derive(Clone)]
pub enum Mark {
    Stroke(Vec<DVec2>),
    Region { start: DVec2, end: DVec2 },
}

pub(super) fn width(size: DVec2) -> f64 {
    (size.x.min(size.y) * 0.008).max(1.5)
}

pub(super) fn region(start: DVec2, end: DVec2, frame: Rect) -> Rect {
    let a = frame.pos + start * frame.size;
    let b = frame.pos + end * frame.size;
    Rect {
        pos: dvec2(a.x.min(b.x), a.y.min(b.y)),
        size: dvec2((a.x - b.x).abs(), (a.y - b.y).abs()),
    }
}

impl Mark {
    /// A tap with the pen is a dot. Both renderers use the same round-capped path.
    pub(super) fn segments(points: &[DVec2], frame: Rect, mut line: impl FnMut(DVec2, DVec2)) {
        let mut a = frame.pos + points[0] * frame.size;
        if points.len() == 1 {
            line(a, a);
        }
        for &point in &points[1..] {
            let b = frame.pos + point * frame.size;
            line(a, b);
            a = b;
        }
    }

    fn paint(&self, image: &mut RgbaImage, frame: Rect) {
        let width = width(frame.size);
        match self {
            Self::Stroke(points) => Self::segments(points, frame, |a, b| {
                stroke(image, a, b, width * 0.5);
            }),
            Self::Region { start, end } => {
                let r = region(*start, *end, frame);
                let x1 = (r.pos.x as u32).min(image.width() - 1);
                let y1 = (r.pos.y as u32).min(image.height() - 1);
                let x2 = ((r.pos.x + r.size.x).ceil() as u32).min(image.width());
                let y2 = ((r.pos.y + r.size.y).ceil() as u32).min(image.height());
                let edge = width.round() as u32;
                for y in y1..y2 {
                    let row_border = (y - y1).min(y2 - 1 - y) < edge;
                    for x in x1..x2 {
                        let pixel = image.get_pixel_mut(x, y);
                        if row_border || (x - x1).min(x2 - 1 - x) < edge {
                            *pixel = Rgba(BORDER);
                        } else {
                            pixel.blend(&Rgba(HIGHLIGHT));
                        }
                    }
                }
            }
        }
    }
}

// Restrict each scanline to the part of the segment within a brush radius of it.
// A single long diagonal drag must not scan the entire screenshot.
fn stroke(image: &mut RgbaImage, a: DVec2, b: DVec2, radius: f64) {
    let delta = b - a;
    let length_sq = (delta.x * delta.x + delta.y * delta.y).max(f64::EPSILON);
    let reach = radius + 0.5;
    let y1 = (a.y.min(b.y) - reach) as u32;
    let y2 = ((a.y.max(b.y) + reach).ceil() as u32).min(image.height());
    for y in y1..y2 {
        let dy = y as f64 + 0.5 - a.y;
        let (left, right) = if delta.y == 0.0 {
            (a.x, b.x)
        } else {
            let x_at = |offset: f64| a.x + delta.x * (offset / delta.y).clamp(0.0, 1.0);
            (x_at(dy - reach), x_at(dy + reach))
        };
        let x1 = (left.min(right) - reach) as u32;
        let x2 = ((left.max(right) + reach).ceil() as u32).min(image.width());
        for x in x1..x2 {
            let dx = x as f64 + 0.5 - a.x;
            let t = ((dx * delta.x + dy * delta.y) / length_sq).clamp(0.0, 1.0);
            let dx = dx - delta.x * t;
            let dy = dy - delta.y * t;
            let distance_sq = dx * dx + dy * dy;
            if distance_sq >= reach * reach {
                continue;
            }
            let mut color = INK;
            color[3] = ((reach - distance_sq.sqrt()) * 255.0).round() as u8;
            image.get_pixel_mut(x, y).blend(&Rgba(color));
        }
    }
}

pub(super) fn render(bytes: &[u8], marks: &[Mark]) -> Result<Vec<u8>, &'static str> {
    let failed = "imageMarkup.failed";
    let decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| failed)?
        .into_decoder()
        .map_err(|_| failed)?;
    let (w, h) = decoder.dimensions();
    // One full-resolution RGBA editing buffer is already 96 MiB at this limit.
    if u64::from(w) * u64::from(h) > 24 * 1024 * 1024 {
        return Err("imageMarkup.tooLarge");
    }
    let mut image = ::image::DynamicImage::from_decoder(decoder)
        .map_err(|_| failed)?
        .into_rgba8();
    let frame = Rect {
        pos: DVec2::default(),
        size: dvec2(w as f64, h as f64),
    };
    for mark in marks {
        mark.paint(&mut image, frame);
    }
    let png =
        psess_gui_platform::image::encode_rgba_png(w, h, image.as_raw()).map_err(|_| failed)?;
    if png.len() as u64 > super::attachments::INLINE_IMAGE_MAX_BYTES {
        return Err("imageMarkup.tooLarge");
    }
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_region_and_edge_to_edge_path_keep_alpha_outside_marks() {
        let pixels = RgbaImage::from_pixel(80, 40, Rgba([12, 34, 56, 0]));
        let bytes = psess_gui_platform::image::encode_rgba_png(80, 40, &pixels).unwrap();
        let marks = [
            Mark::Region {
                start: dvec2(0.75, 0.75),
                end: dvec2(0.25, 0.25),
            },
            Mark::Stroke(vec![dvec2(1.0, 0.0), dvec2(0.0, 1.0)]),
            Mark::Stroke(vec![dvec2(0.0, 0.0)]),
        ];
        let png = render(&bytes, &marks).unwrap();
        let result = ::image::load_from_memory(&png).unwrap().into_rgba8();
        assert_eq!(result.dimensions(), (80, 40));
        assert_eq!(result[(20, 10)].0, BORDER);
        let fill = result[(32, 14)];
        assert!(fill[0] > fill[1] && fill[1] > fill[2]);
        assert_eq!(fill[3], HIGHLIGHT[3]);
        assert_eq!(result[(40, 19)].0, INK);
        assert!(result[(0, 0)][3] > 0);
        assert_eq!(result[(78, 39)], pixels[(78, 39)]);
    }
}
