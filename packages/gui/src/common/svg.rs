use resvg::{tiny_skia, usvg};

/// Host-supplied drawings must not read local files or load nested documents.
pub(crate) fn resolvers<'a>() -> usvg::Resolvers<'a> {
    usvg::Resolvers {
        image_href: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _, _| None),
            resolve_string: Box::new(|_, _, _| None),
        },
        ..Default::default()
    }
}

/// tiny-skia premultiplies alpha; GUI textures and exported PNGs use straight alpha.
pub(crate) fn straight_rgba(pixmap: tiny_skia::Pixmap) -> Vec<u8> {
    let mut rgba = pixmap.take();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        if alpha > 0 && alpha < 255 {
            for channel in &mut pixel[..3] {
                *channel = ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    rgba
}
