use crate::makepad_draw::*;
use ::image::codecs::jpeg::JpegDecoder;
use ::image::codecs::png::PngDecoder;
use ::image::{AnimationDecoder, DynamicImage, ImageDecoder};
use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::io::{BufRead, BufReader, Cursor, Seek};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::cell::OnceCell;
use std::rc::Rc;
use std::sync::Arc;

#[derive(Live, LiveHook, Clone, Copy)]
#[live_ignore]
pub enum ImageFit {
    #[pick] Stretch,
    Horizontal,
    Vertical,
    Smallest,
    Biggest,
    Size
}

impl Default for ImageFit {
    fn default() -> Self {
        ImageFit::Stretch
    }
}

#[derive(Debug, Default, Clone)] 
pub struct ImageBuffer {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u32>,
    pub animation: Option<TextureAnimation>,
}

impl ImageBuffer {
    pub fn new(in_data: &[u8], width: usize, height: usize) -> Result<ImageBuffer, ImageError> {
        let mut out = Vec::new();
        let pixels = width * height;
        out.resize(pixels, 0u32);
        // input pixel packing
        match in_data.len() / pixels {
            4 => for i in 0..pixels {
                let r = in_data[i*4];
                let g = in_data[i*4+1];
                let b = in_data[i*4+2];
                let a = in_data[i*4+3];
                out[i] = ((a as u32)<<24) | ((r as u32)<<16) | ((g as u32)<<8) | ((b as u32)<<0);
            }
            3 => for i in 0..pixels {
                let r = in_data[i*3];
                let g = in_data[i*3+1];
                let b = in_data[i*3+2];
                out[i] = 0xff000000 | ((r as u32)<<16) | ((g as u32)<<8) | ((b as u32)<<0);
            }
            2 => for i in 0..pixels {
                let r = in_data[i*2];
                let a = in_data[i*2+1];
                out[i] = ((a as u32)<<24) | ((r as u32)<<16) | ((r as u32)<<8) | ((r as u32)<<0);
            }
            1 => for i in 0..pixels {
                let r = in_data[i];
                out[i] = ((0xff as u32)<<24) | ((r as u32)<<16) | ((r as u32)<<8) | ((r as u32)<<0);
            }
            unsupported => {
                return Err(ImageError::InvalidPixelAlignment(unsupported));
            }     
        }
        Ok(ImageBuffer {
            width,
            height,
            data: out,
            animation: None
        })
    }
    
    pub fn into_new_texture(self, cx:&mut Cx)->Texture{
        let texture = Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 {
            width: self.width,
            height: self.height,
            data: Some(self.data),
            updated: TextureUpdated::Full,
        });
        texture.set_animation(cx, self.animation);
        texture
    }
    
    pub fn from_png(data: &[u8]) -> Result<Self, ImageError> {
        ImageKind::Png.decode(Cursor::new(data))
    }

    fn decode_png<R: BufRead + Seek>(decoder: PngDecoder<R>) -> Result<Self, ImageError> {
        if decoder.is_apng().map_err(ImageError::PngDecode)? {
            return Self::decode_animated_png(decoder);
        }
        let image = DynamicImage::from_decoder(decoder).map_err(ImageError::PngDecode)?;
        Self::from_decoded(image)
    }

    /// Packs every composited APNG frame left to right, then top to bottom, into one
    /// texture as wide as `Cx::max_texture_width` allows, with one spare frame row.
    fn decode_animated_png<R: BufRead + Seek>(decoder: PngDecoder<R>) -> Result<ImageBuffer, ImageError> {
        let (width, height) = decoder.dimensions();
        let (width, height) = (width as usize, height as usize);
        let fits_horizontal = Cx::max_texture_width() / width;
        if fits_horizontal == 0 {
            return Err(ImageError::UnsupportedFormat);
        }
        let total_width = fits_horizontal * width;
        let mut data = Vec::new();
        let mut num_frames = 0;
        let (mut x0, mut y0) = (0, 0);
        let frames = decoder.apng().map_err(ImageError::PngDecode)?.into_frames();
        for frame in frames {
            let frame = frame.map_err(ImageError::PngDecode)?;
            let rgba = frame.buffer().as_raw();
            data.resize(data.len().max((y0 + height) * total_width), 0);
            for y in 0..height {
                let row = &rgba[y * width * 4..(y + 1) * width * 4];
                let out = &mut data[(y0 + y) * total_width + x0..][..width];
                for (out, p) in out.iter_mut().zip(row.chunks_exact(4)) {
                    *out = ((p[3] as u32)<<24) | ((p[0] as u32)<<16) | ((p[1] as u32)<<8) | (p[2] as u32);
                }
            }
            num_frames += 1;
            x0 += width;
            if x0 >= total_width {
                y0 += height;
                x0 = 0
            }
        }
        let total_height = (num_frames / fits_horizontal + 1) * height;
        data.resize(total_width * total_height, 0);
        Ok(ImageBuffer {
            width: total_width,
            height: total_height,
            data,
            animation: Some(TextureAnimation {
                width,
                height,
                num_frames,
            }),
        })
    }

    pub fn from_jpg(data: &[u8]) -> Result<Self, ImageError> {
        ImageKind::Jpeg.decode(Cursor::new(data))
    }

    /// Packs 8-bit gray, gray-alpha, RGB and RGBA directly; other depths go through RGBA8.
    fn from_decoded(image: DynamicImage) -> Result<Self, ImageError> {
        let (width, height) = (image.width() as usize, image.height() as usize);
        match image {
            DynamicImage::ImageLuma8(_)
            | DynamicImage::ImageLumaA8(_)
            | DynamicImage::ImageRgb8(_)
            | DynamicImage::ImageRgba8(_) => Self::new(image.as_bytes(), width, height),
            image => Self::new(image.into_rgba8().as_raw(), width, height),
        }
    }
}

#[derive(Clone, Copy)]
enum ImageKind {
    Jpeg,
    Png,
}

impl ImageKind {
    fn for_path(path: &Path) -> Result<Self, ImageError> {
        let extension = path.extension().ok_or(ImageError::UnsupportedFormat)?;
        if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
            Ok(Self::Jpeg)
        } else if extension.eq_ignore_ascii_case("png") {
            Ok(Self::Png)
        } else {
            Err(ImageError::UnsupportedFormat)
        }
    }

    fn dimensions(self, data: &[u8]) -> Result<(usize, usize), ImageError> {
        let reader = Cursor::new(data);
        let (width, height) = match self {
            Self::Jpeg => JpegDecoder::new(reader).map_err(ImageError::JpgDecode)?.dimensions(),
            Self::Png => PngDecoder::new(reader).map_err(ImageError::PngDecode)?.dimensions(),
        };
        Ok((width as usize, height as usize))
    }

    fn decode<R: BufRead + Seek>(self, reader: R) -> Result<ImageBuffer, ImageError> {
        match self {
            Self::Jpeg => {
                let decoder = JpegDecoder::new(reader).map_err(ImageError::JpgDecode)?;
                let image = DynamicImage::from_decoder(decoder).map_err(ImageError::JpgDecode)?;
                ImageBuffer::from_decoded(image)
            }
            Self::Png => {
                let decoder = PngDecoder::new(reader).map_err(ImageError::PngDecode)?;
                ImageBuffer::decode_png(decoder)
            }
        }
    }

    fn decode_file(self, path: &Path) -> Result<ImageBuffer, ImageError> {
        let file = File::open(path).map_err(|_| ImageError::PathNotFound(path.into()))?;
        self.decode(BufReader::new(file))
    }
}

#[derive(Clone)]
pub(crate) enum ImageCacheEntry {
    Loaded(Texture),
    Loading(Rc<PendingImage>),
}

// All widgets awaiting one decode share its outcome, even if one was hidden
// when the signal arrived or the same path has already been retried.
pub(crate) struct PendingImage {
    pub size: Option<(usize, usize)>,
    pub result: OnceCell<Option<Texture>>,
}

/// Posted once when an asynchronous read or decode fails.
#[derive(Debug)]
pub struct ImageLoadError {
    pub image_path: Arc<Path>,
    pub error: ImageError,
}

struct ImageLoader {
    pool: RevThreadPool,
    completed: ToUIReceiver<(Arc<Path>, Result<ImageBuffer, ImageError>)>,
}

#[derive(Default)]
pub(crate) struct ImageCache {
    map: HashMap<Arc<Path>, ImageCacheEntry>,
    loader: Option<ImageLoader>,
}

impl ImageCache {
    fn begin(&mut self, path: Arc<Path>, size: Option<(usize, usize)>) -> ImageCacheEntry {
        let entry = ImageCacheEntry::Loading(Rc::new(PendingImage {
            size,
            result: OnceCell::new(),
        }));
        self.map.insert(path, entry.clone());
        entry
    }

    pub(crate) fn request(
        cx: &mut Cx,
        path: &Path,
        data: Option<Arc<Vec<u8>>>,
    ) -> Result<ImageCacheEntry, ImageError> {
        if let Some(entry) = cx.global::<Self>().map.get(path) {
            return Ok(entry.clone());
        }

        let kind = ImageKind::for_path(path)?;
        let size = data.as_ref().map(|bytes| kind.dimensions(bytes)).transpose()?;
        if cx.get_global::<Self>().loader.is_none() {
            // Large images need both decoder buffers and the packed texture.
            let count = cx.cpu_cores().saturating_sub(2).clamp(1, 3);
            let pool = RevThreadPool::new(cx, count);
            cx.get_global::<Self>().loader = Some(ImageLoader {
                pool,
                completed: ToUIReceiver::default(),
            });
            cx.add_ui_signal_handler(Self::publish);
        }

        let cache = cx.get_global::<Self>();
        let path = Arc::<Path>::from(path);
        let entry = cache.begin(path.clone(), size);
        let loader = cache.loader.as_ref().unwrap();
        let completed = loader.completed.sender();
        loader.pool.execute_rev(move || {
            let result = match data {
                Some(bytes) => kind.decode(Cursor::new(bytes.as_slice())),
                None => kind.decode_file(&path),
            };
            let _ = completed.send((path, result));
        });
        Ok(entry)
    }

    // The requesting widget can disappear before the worker finishes. Drain
    // once per context rather than relying on event delivery to any Image.
    fn publish(cx: &mut Cx) {
        if !UiSignal::current().includes(UiSignal::BROADCAST) {
            return;
        }
        while let Ok((path, result)) = cx.get_global::<Self>().loader.as_ref().unwrap().completed.try_recv() {
            Self::finish(cx, path, result);
        }
    }

    fn finish(cx: &mut Cx, path: Arc<Path>, result: Result<ImageBuffer, ImageError>) {
        // A synchronous load may have already filled this slot.
        if !matches!(cx.get_global::<Self>().map.get(&path), Some(ImageCacheEntry::Loading(_))) {
            return;
        }
        match result {
            Ok(buffer) => {
                let texture = buffer.into_new_texture(cx);
                cx.get_global::<Self>().store(path, texture);
            }
            Err(error) => {
                if let Some(ImageCacheEntry::Loading(pending)) = cx.get_global::<Self>().map.remove(&path) {
                    pending.result.set(None).unwrap();
                    cx.action(ImageLoadError { image_path: path, error });
                }
            }
        }
    }

    fn store(&mut self, path: Arc<Path>, texture: Texture) {
        let slot = self.map.entry(path);
        if let std::collections::hash_map::Entry::Occupied(entry) = &slot {
            if let ImageCacheEntry::Loading(pending) = entry.get() {
                pending.result.set(Some(texture.clone())).unwrap();
            }
        }
        slot.insert_entry(ImageCacheEntry::Loaded(texture));
    }

    pub(crate) fn load_source(cx: &mut Cx, source: &LiveDependency) -> Option<Texture> {
        let path = source.as_str();
        if path.is_empty() {
            return None;
        }
        match Self::load_dependency(cx, path) {
            Ok(texture) => Some(texture),
            Err(err) => {
                error!("Cannot load image {}: {}", path, err);
                None
            }
        }
    }

    fn load_dependency(cx: &mut Cx, image_path: &str) -> Result<Texture, ImageError> {
        let path = Path::new(image_path);
        Self::load(cx, path, |cx| {
            let kind = ImageKind::for_path(path)?;
            let data = cx.take_dependency(image_path).map_err(|_| ImageError::PathNotFound(path.into()))?;
            kind.decode(Cursor::new(data.as_slice()))
        })
    }

    fn load(
        cx: &mut Cx,
        path: &Path,
        decode: impl FnOnce(&mut Cx) -> Result<ImageBuffer, ImageError>,
    ) -> Result<Texture, ImageError> {
        if let Some(ImageCacheEntry::Loaded(texture)) = cx.global::<Self>().map.get(path) {
            return Ok(texture.clone());
        }
        let texture = decode(cx)?.into_new_texture(cx);
        cx.get_global::<Self>().store(path.into(), texture.clone());
        Ok(texture)
    }
}

/// The possible errors that can occur when loading or creating an image texture.
#[derive(Debug)]
pub enum ImageError {
    /// The image data buffer was empty or otherwise invalid.
    EmptyData,
    /// The image's pixel data was not aligned to 3-byte or 4-byte pixels.
    /// The unsupported alignment value (in bytes) is included.
    InvalidPixelAlignment(usize),
    /// The image data could not be decoded as a JPEG.
    JpgDecode(::image::ImageError),
    /// The image file at the given resource path could not be found.
    PathNotFound(PathBuf),
    /// The image data could not be decoded as a PNG.
    PngDecode(::image::ImageError),
    /// The image data was in an unsupported format.
    /// Currently, only JPEG and PNG are supported.
    UnsupportedFormat,
}


impl Error for ImageError {}

impl std::fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

pub trait ImageCacheImpl {
    fn get_texture(&self, id: usize) -> &Option<Texture>;
    fn set_texture(&mut self, cx: &mut Cx, texture: Option<Texture>, id: usize);

    fn load_png_from_data(&mut self, cx: &mut Cx, data: &[u8], id: usize) -> Result<(), ImageError> {
        let texture = ImageBuffer::from_png(data)?.into_new_texture(cx);
        self.set_texture(cx, Some(texture), id);
        Ok(())
    }

    fn load_jpg_from_data(&mut self, cx: &mut Cx, data: &[u8], id: usize) -> Result<(), ImageError> {
        let texture = ImageBuffer::from_jpg(data)?.into_new_texture(cx);
        self.set_texture(cx, Some(texture), id);
        Ok(())
    }

    fn load_image_file_by_path(
        &mut self,
        cx: &mut Cx,
        image_path: &Path,
        id: usize,
    ) -> Result<(), ImageError> {
        let texture = ImageCache::load(cx, image_path, |_| {
            ImageKind::for_path(image_path)?.decode_file(image_path)
        })?;
        self.set_texture(cx, Some(texture), id);
        Ok(())
    }

    fn load_image_dep_by_path(
        &mut self,
        cx: &mut Cx,
        image_path: &str,
        id: usize,
    ) -> Result<(), ImageError> {
        let texture = ImageCache::load_dependency(cx, image_path)?;
        self.set_texture(cx, Some(texture), id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::Image;
    use crate::widget::Widget;

    fn solid(width: usize) -> ImageBuffer {
        ImageBuffer::new(&vec![255; width], width, 1).unwrap()
    }

    #[test]
    fn image_cache_hit_supersedes_a_slow_request_without_stealing_its_result() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut first = Image::new(&mut cx);
        let mut second = Image::new(&mut cx);
        let slow = Path::new("slow.png");
        let fast = Path::new("fast.png");
        let fast_texture = solid(2).into_new_texture(&mut cx);
        let cache = cx.global::<ImageCache>();
        cache.begin(slow.into(), None);
        cache.store(fast.into(), fast_texture);

        first.load_image_file_by_path_async(&mut cx, slow).unwrap();
        second.load_image_file_by_path_async(&mut cx, slow).unwrap();
        first.load_image_file_by_path_async(&mut cx, fast).unwrap();
        ImageCache::finish(&mut cx, slow.into(), Ok(solid(3)));
        first.handle_event(&mut cx, &Event::Signal, &mut Scope::empty());
        second.handle_event(&mut cx, &Event::Signal, &mut Scope::empty());
        assert_eq!(first.size_in_pixels(&mut cx), Some((2, 1)));
        assert_eq!(second.size_in_pixels(&mut cx), Some((3, 1)));
    }

    #[test]
    fn image_cache_failure_releases_the_path_and_does_not_attach_a_late_waiter_to_a_retry() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut first = Image::new(&mut cx);
        let mut retry = Image::new(&mut cx);
        let path = Path::new("retry.png");
        cx.global::<ImageCache>().begin(path.into(), None);
        first.load_image_file_by_path_async(&mut cx, path).unwrap();
        let actions = cx.capture_actions(|cx| {
            ImageCache::finish(cx, path.into(), Err(ImageError::EmptyData));
        });
        let failure = actions[0].downcast_ref::<ImageLoadError>().unwrap();
        assert_eq!(failure.image_path.as_ref(), path);
        assert!(matches!(failure.error, ImageError::EmptyData));
        assert!(matches!(
            retry.load_image_from_data_async(&mut cx, path, Arc::new(vec![1])),
            Err(ImageError::PngDecode(_))
        ));

        cx.global::<ImageCache>().begin(path.into(), None);
        retry.load_image_file_by_path_async(&mut cx, path).unwrap();
        ImageCache::finish(&mut cx, path.into(), Ok(solid(4)));
        first.handle_event(&mut cx, &Event::Signal, &mut Scope::empty());
        retry.handle_event(&mut cx, &Event::Signal, &mut Scope::empty());
        assert!(!first.has_texture());
        assert_eq!(retry.size_in_pixels(&mut cx), Some((4, 1)));
    }

    #[test]
    fn image_cache_sync_replacement_wins_even_for_the_same_path() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut image = Image::new(&mut cx);
        let path = Path::new("sync.png");
        cx.global::<ImageCache>().begin(path.into(), None);
        image.load_image_file_by_path_async(&mut cx, path).unwrap();
        let texture = ImageCache::load(&mut cx, path, |_| Ok(solid(2))).unwrap();
        ImageCache::finish(&mut cx, path.into(), Ok(solid(5)));
        image.handle_event(&mut cx, &Event::Signal, &mut Scope::empty());
        assert_eq!(image.get_texture(0).as_ref().unwrap().texture_id(), texture.texture_id());
        image.load_image_file_by_path_async(&mut cx, path).unwrap();
        assert_eq!(image.size_in_pixels(&mut cx), Some((2, 1)));
    }

    #[test]
    fn image_cache_invalid_request_cancels_older_preview_and_reports_the_error() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut image = Image::new(&mut cx);
        let path = Path::new("old.png");
        cx.global::<ImageCache>().begin(path.into(), None);
        image.load_image_file_by_path_async(&mut cx, path).unwrap();
        assert!(matches!(
            image.load_image_file_by_path_async(&mut cx, Path::new("unsupported.gif")),
            Err(ImageError::UnsupportedFormat)
        ));
        ImageCache::finish(&mut cx, path.into(), Ok(solid(3)));
        image.handle_event(&mut cx, &Event::Signal, &mut Scope::empty());
        assert!(!image.has_texture());
    }

    #[test]
    fn multi_image_uses_each_dependency_in_its_own_texture_slot() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut image = crate::multi_image::MultiImage::new(&mut cx);
        let mut nodes = vec![LiveNode::from_value(LiveValue::Object)];
        let sources = [live_id!(source1), live_id!(source2), live_id!(source3), live_id!(source4)];
        for (i, source) in sources.into_iter().enumerate() {
            let path = format!("layer-{i}.png");
            let texture = solid(i + 1).into_new_texture(&mut cx);
            cx.global::<ImageCache>().store(Path::new(&path).into(), texture);
            nodes.push(LiveNode::from_id_value(source, LiveValue::Dependency(Arc::new(path))));
        }
        nodes.push(LiveNode::from_value(LiveValue::Close));
        image.apply_over(&mut cx, &nodes);
        for i in 0..4 {
            let texture = image.get_texture(i).as_ref().unwrap();
            assert_eq!(texture.get_format(&cx).vec_width_height(), Some((i + 1, 1)));
        }
    }

    #[test]
    fn png_preserves_alpha_and_argb_packing() {
        let png = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0xf4, 0x22, 0x7f,
            0x8a, 0x00, 0x00, 0x00, 0x0f, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
            0x1f, 0x08, 0x1b, 0x00, 0x10, 0x79, 0x03, 0x7e, 0x7d, 0x63, 0xce, 0xd7, 0x00, 0x00, 0x00, 0x00,
            0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let image = ImageBuffer::from_png(&png).unwrap();
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(image.data, [0xffff0000, 0x8000ff00]);
        assert!(image.animation.is_none());
    }

    #[test]
    fn apng_composes_subframes_and_disposes_background() {
        // Red/blue canvas; half-alpha green over blue; then clear that subframe
        // and replace red with opaque green. The decoder must return full frames.
        let png = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0xf4, 0x22,
            0x7f, 0x8a, 0x00, 0x00, 0x00, 0x08, 0x61, 0x63, 0x54, 0x4c, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00,
            0x00, 0x00, 0xce, 0xed, 0xba, 0xc0, 0x00, 0x00, 0x00, 0x1a, 0x66, 0x63, 0x54, 0x4c, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x0a, 0x00, 0x00, 0xf9, 0x29, 0xb6, 0x79, 0x00, 0x00, 0x00, 0x0e,
            0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0x00, 0x42, 0xff, 0x01, 0x0f, 0xf9,
            0x03, 0xfd, 0x85, 0x11, 0x99, 0x76, 0x00, 0x00, 0x00, 0x1a, 0x66, 0x63, 0x54, 0x4c, 0x00, 0x00,
            0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x0a, 0x01, 0x01, 0x6e, 0x9e, 0x04, 0x13, 0x00, 0x00, 0x00, 0x11,
            0x66, 0x64, 0x41, 0x54, 0x00, 0x00, 0x00, 0x02, 0x78, 0x9c, 0x63, 0x60, 0xf8, 0xcf, 0xd0, 0x00,
            0x00, 0x03, 0x82, 0x01, 0x80, 0xe1, 0xc4, 0x91, 0x83, 0x00, 0x00, 0x00, 0x1a, 0x66, 0x63, 0x54,
            0x4c, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x0a, 0x00, 0x00, 0x2c, 0x9a, 0x09, 0xed, 0x00,
            0x00, 0x00, 0x11, 0x66, 0x64, 0x41, 0x54, 0x00, 0x00, 0x00, 0x04, 0x78, 0x9c, 0x63, 0x60, 0xf8,
            0xcf, 0xf0, 0x1f, 0x00, 0x04, 0x01, 0x01, 0xff, 0x9a, 0x25, 0xa2, 0x2a, 0x00, 0x00, 0x00, 0x00,
            0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let image = ImageBuffer::from_png(&png).unwrap();
        let animation = image.animation.unwrap();
        assert_eq!((animation.width, animation.height, animation.num_frames), (2, 1, 3));
        assert_eq!(&image.data[..3], &[0xffff0000, 0xff0000ff, 0xffff0000]);
        let blended = image.data[3];
        // The decoder composites in floating point before quantizing each channel to u8.
        for (shift, expected) in [(24, 255), (16, 0), (8, 128), (0, 127)] {
            assert!(((blended >> shift) & 255).abs_diff(expected) <= 1);
        }
        assert_eq!(&image.data[4..6], &[0xff00ff00, 0]);
    }

    #[test]
    fn jpeg_decodes_rgb_and_reports_corrupt_headers() {
        let mut jpeg = Vec::new();
        ::image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode(&[255, 255, 255], 1, 1, ::image::ExtendedColorType::Rgb8)
            .unwrap();
        let kind = ImageKind::for_path(Path::new("photo.JPEG")).unwrap();
        assert_eq!(kind.dimensions(&jpeg).unwrap(), (1, 1));
        let image = ImageBuffer::from_jpg(&jpeg).unwrap();
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!(image.data, [0xffffffff]);
        assert!(matches!(
            ImageBuffer::from_jpg(b"\xff\xd8invalid"),
            Err(ImageError::JpgDecode(_))
        ));
    }
}
