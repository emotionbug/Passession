//! Packed Windows DIBs use BMP encoding without the BITMAPFILEHEADER.

use image::{DynamicImage, codecs::bmp::BmpDecoder};
use std::io::Cursor;

const V5_HEADER: usize = 124;
const BGRA_MASKS: [u8; 16] = [0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 255];
const BI_BITFIELDS: u32 = 3;

pub(super) fn size(rgba: &[u8]) -> usize {
    V5_HEADER + rgba.len()
}

// Positive height (bottom-up) for readers that don't support top-down images.
pub(super) fn write(dst: &mut [u8], width: u32, height: u32, rgba: &[u8]) {
    let (header, pixels) = dst.split_at_mut(V5_HEADER);
    header.fill(0);
    header[..4].copy_from_slice(&(V5_HEADER as u32).to_le_bytes());
    header[4..8].copy_from_slice(&width.to_le_bytes());
    header[8..12].copy_from_slice(&height.to_le_bytes());
    header[12..14].copy_from_slice(&1u16.to_le_bytes());
    header[14..16].copy_from_slice(&32u16.to_le_bytes());
    header[16..20].copy_from_slice(&BI_BITFIELDS.to_le_bytes());
    header[20..24].copy_from_slice(&(rgba.len() as u32).to_le_bytes());
    header[40..56].copy_from_slice(&BGRA_MASKS);
    header[56..60].copy_from_slice(&0x73524742u32.to_le_bytes()); // LCS_sRGB
    header[108..112].copy_from_slice(&4u32.to_le_bytes()); // LCS_GM_IMAGES
    let row = width as usize * 4;
    for (dst, src) in pixels
        .chunks_exact_mut(row)
        .zip(rgba.chunks_exact(row).rev())
    {
        for (out, &[r, g, b, a]) in dst
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<4>().0)
        {
            *out = [b, g, r, a];
        }
    }
}

pub(super) fn decode(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let header = u32::from_le_bytes(data.get(..4)?.try_into().ok()?) as usize;
    let dib = data.get(..header)?;
    let bitmap;
    let decoder = if matches!(header, 108 | 124)
        && (dib[16..20] == BI_BITFIELDS.to_le_bytes()
            || (dib[14..16] == 32u16.to_le_bytes()
                && dib[16..20] == [0; 4]
                && dib[52..56] == BGRA_MASKS[12..]))
    {
        // Some V4/V5 producers repeat the RGB masks after the header; others
        // place pixels directly there. Specify the pixel offset explicitly.
        let mut offset = header;
        if data.get(header..header + 12) == Some(&dib[40..52]) && dib[40..52] != [0; 12] {
            let width = u32::from_le_bytes(dib[4..8].try_into().ok()?) as usize;
            let height = i32::from_le_bytes(dib[8..12].try_into().ok()?).unsigned_abs() as usize;
            let bits = u16::from_le_bytes(dib[14..16].try_into().ok()?) as usize;
            let stride = width.checked_mul(bits)?.div_ceil(32).checked_mul(4)?;
            if data.len() - header - 12 >= stride.checked_mul(height)? {
                offset += 12;
            }
        }
        let colors = u32::from_le_bytes(dib[32..36].try_into().ok()?) as usize;
        offset = offset.checked_add(colors.checked_mul(4)?)?;
        let size = u32::try_from(data.len()).ok()?.checked_add(14)?;
        let start = u32::try_from(offset).ok()?.checked_add(14)?;
        let mut bmp = Vec::with_capacity(size as usize);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&size.to_le_bytes());
        bmp.extend_from_slice(&[0; 4]);
        bmp.extend_from_slice(&start.to_le_bytes());
        bmp.extend_from_slice(data);
        // Chromium can set an alpha mask on 32-bit BI_RGB data. Tell the
        // decoder to use the masks rather than treating alpha as padding.
        bmp[30..34].copy_from_slice(&BI_BITFIELDS.to_le_bytes());
        if dib[40..52] == [0; 12] {
            bmp[54..66].copy_from_slice(&BGRA_MASKS[..12]);
        }
        bitmap = bmp;
        BmpDecoder::new(Cursor::new(bitmap.as_slice())).ok()?
    } else {
        // The decoder understands packed palettes, RLE4/8 and INFOHEADER masks.
        BmpDecoder::new_without_file_header(Cursor::new(data)).ok()?
    };
    let rgba = DynamicImage::from_decoder(decoder).ok()?.into_rgba8();
    Some((rgba.width(), rgba.height(), rgba.into_raw()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottom_up_bgra_and_truncated_pixels() {
        let rgba = [1, 2, 3, 128, 4, 5, 6, 255];
        let mut data = vec![0; size(&rgba)];
        write(&mut data, 1, 2, &rgba);
        assert_eq!(&data[V5_HEADER..], &[6, 5, 4, 255, 3, 2, 1, 128]);
        assert_eq!(decode(&data), Some((1, 2, rgba.to_vec())));
        data.pop();
        assert!(decode(&data).is_none());
    }

    #[test]
    fn padded_top_down_bgr_and_v5_alpha() {
        let mut data = vec![0; 40];
        data[0] = 40;
        data[4] = 1;
        data[8..12].copy_from_slice(&(-2i32).to_le_bytes());
        data[12] = 1;
        data[14] = 24;
        data.extend_from_slice(&[3, 2, 1, 0, 6, 5, 4, 0]);
        assert_eq!(
            decode(&data),
            Some((1, 2, vec![1, 2, 3, 255, 4, 5, 6, 255]))
        );
        data.resize(132, 0);
        data[0] = 124;
        data[14] = 32;
        data[40..56].copy_from_slice(&BGRA_MASKS);
        data[124..].copy_from_slice(&[3, 2, 1, 42, 6, 5, 4, 128]);
        let expected = Some((1, 2, vec![1, 2, 3, 42, 4, 5, 6, 128]));
        assert_eq!(decode(&data), expected);
        data[16] = 3;
        data.splice(124..124, BGRA_MASKS[..12].iter().copied());
        assert_eq!(decode(&data), expected);
    }

    #[test]
    fn compressed_palette_bitmap() {
        let mut data = vec![0; 40];
        data[0] = 40;
        data[4] = 2;
        data[8] = 1;
        data[12] = 1;
        data[14] = 8;
        data[16] = 1; // BI_RLE8
        data[32] = 2;
        data.extend_from_slice(&[0, 0, 0, 0, 3, 2, 1, 0]);
        data.extend_from_slice(&[2, 1, 0, 1]);
        assert_eq!(
            decode(&data),
            Some((2, 1, vec![1, 2, 3, 255, 1, 2, 3, 255]))
        );
    }
}
