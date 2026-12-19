//! Queued image decoding (raster via `image`, SVG via `resvg`) and GUI textures, plus the
//! material file icon cache (Flutter `MaterialFileIcon`, `SvgPicture`, `Image.memory`).
//! Jobs are shared with assistant images. Finished pixels arrive through a `ToUISender`
//! (Signal wake) and become textures in [`poll`].

use std::cell::RefCell;
use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::collections::VecDeque;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Condvar, Mutex};

use makepad_widgets::image_cache::ImageBuffer;
use makepad_widgets::*;

use super::icons_data::{EXTENSION_TO_ICON, SVG_ICONS};
use crate::common::host_http::{IMAGE_MAX_BYTES, MAX_BASE64_BYTES};

mod input;
pub(crate) mod metrics;
pub use input::ImageUri;
pub(crate) use input::{Consumer, Input, MAX_URI_BYTES, TOO_LARGE, WeakImageUri, Work};
use metrics::{Changes, Metrics, Resource, Resources};

/// Decoded RGBA pixels (straight alpha).
pub struct Decoded {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// The largest side a decoded image keeps (textures above this are downscaled).
pub const MAX_SIDE: u32 = 4096;

// A small output box does not make allocating the original bitmap safe.
// Limit both the native color representation and the RGBA equivalent.
const MAX_SOURCE_SIDE: u32 = 16_384;
const MAX_RASTER_BYTES: u64 = 128 << 20;

pub(crate) fn too_large() -> String {
    super::i18n::t("panels.file.tooLargeToDisplay")
}

/// Translate on the GUI thread. Corrupt image data can use the supplied
/// alt text, but transport errors and budget violations must be explicit.
pub(crate) fn display_error(error: &str) -> Option<String> {
    match error {
        TOO_LARGE => Some(too_large()),
        crate::common::host_http::INVALID_IMAGE_BODY => {
            Some(crate::common::tr("tailnet.invalidHttpResponse"))
        }
        _ => None,
    }
}

fn check_input(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > IMAGE_MAX_BYTES {
        return Err(TOO_LARGE.into());
    }
    Ok(())
}

pub fn is_svg(bytes: &[u8], mime: &str) -> bool {
    if mime.split(';').next().map(str::trim) == Some("image/svg+xml") {
        return true;
    }
    let head = &bytes[..bytes.len().min(512)];
    let head = String::from_utf8_lossy(head);
    head.contains("<svg")
}

/// The Files preview is width-constrained, unlike the zoomable file view.
/// Retain the full height for tall images, not a square thumbnail.
#[derive(Clone, Copy)]
enum Display {
    Markdown,
    File,
    Icon,
}

impl Display {
    fn bounds(self) -> (u32, u32) {
        match self {
            Self::Markdown => (2048, MAX_SIDE),
            Self::File => (MAX_SIDE, MAX_SIDE),
            Self::Icon => (64, 64),
        }
    }

    fn reserve(self, bytes: usize) -> Option<Work> {
        let (width, height) = self.bounds();
        Work::reserve(Consumer::Files, bytes, width, height)
    }

    fn decode(self, bytes: &[u8], mime: &str) -> Result<Decoded, String> {
        check_input(bytes)?;
        let (width, height) = self.bounds();
        if is_svg(bytes, mime) {
            return decode_svg(bytes, |w, h| {
                let fit = (width as f32 / w).min(height as f32 / h);
                match self {
                    Self::Markdown => fit.min(1.0),
                    Self::File => (512.0 / w.max(h)).max(1.0).min(fit),
                    Self::Icon => fit,
                }
            });
        }
        decode_raster(bytes, width, height).map(|(decoded, _)| decoded)
    }
}

/// Decodes `bytes` to fit inside `max_width` x `max_height` pixels (each at most [`MAX_SIDE`]):
/// rasters only shrink, SVGs render at the scale that fills the box. The flag tells whether the
/// pixels are the source's full resolution (a raster that already fit), so a larger box could
/// not sharpen them.
pub fn decode_to_fit(
    bytes: &[u8],
    mime: &str,
    max_width: u32,
    max_height: u32,
) -> Result<(Decoded, bool), String> {
    check_input(bytes)?;
    let (max_width, max_height) = (max_width.clamp(1, MAX_SIDE), max_height.clamp(1, MAX_SIDE));
    if is_svg(bytes, mime) {
        let decoded = decode_svg(bytes, |w, h| {
            (max_width as f32 / w).min(max_height as f32 / h)
        })?;
        return Ok((decoded, false));
    }
    decode_raster(bytes, max_width, max_height)
}

fn decode_raster(bytes: &[u8], max_width: u32, max_height: u32) -> Result<(Decoded, bool), String> {
    use ::image::{DynamicImage, ImageDecoder, ImageError, ImageReader, Limits};

    let explain = |error: ImageError| match error {
        ImageError::Limits(_) => TOO_LARGE.to_owned(),
        _ => error.to_string(),
    };
    let mut reader = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE);
    limits.max_image_height = Some(MAX_SOURCE_SIDE);
    limits.max_alloc = Some(MAX_RASTER_BYTES);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(explain)?;
    let (width, height) = decoder.dimensions();
    if width > MAX_SOURCE_SIDE
        || height > MAX_SOURCE_SIDE
        || u64::from(width) * u64::from(height) * 4 > MAX_RASTER_BYTES
        || decoder.total_bytes() > MAX_RASTER_BYTES
    {
        return Err(TOO_LARGE.into());
    }
    let image = DynamicImage::from_decoder(decoder).map_err(explain)?;
    let fits = width <= max_width && height <= max_height;
    let image = if fits {
        image
    } else if u64::from(width) * u64::from(height.min(max_height)) * 16 > 64 << 20 {
        // Triangle uses an intermediate RGBA32F image, original width by
        // output height. Use area downsampling without that buffer instead.
        image.thumbnail(max_width, max_height)
    } else {
        image.resize(
            max_width,
            max_height,
            ::image::imageops::FilterType::Triangle,
        )
    };
    let rgba = image.into_rgba8();
    Ok((
        Decoded {
            width: rgba.width() as usize,
            height: rgba.height() as usize,
            rgba: rgba.into_raw(),
        },
        fits,
    ))
}

/// Renders an SVG at `scale(width, height)` of its intrinsic size, the longer side capped at
/// [`MAX_SIDE`].
fn decode_svg(bytes: &[u8], scale: impl Fn(f32, f32) -> f32) -> Result<Decoded, String> {
    use resvg::{tiny_skia, usvg};
    use std::io::Read;

    // usvg's from_data expands gzip without an output limit. Keep SVGZ
    // support but never pass a compressed payload through that path.
    let mut expanded = Vec::new();
    let xml = if bytes.starts_with(&[0x1f, 0x8b]) {
        flate2::read::GzDecoder::new(bytes)
            .take(IMAGE_MAX_BYTES as u64 + 1)
            .read_to_end(&mut expanded)
            .map_err(|error| error.to_string())?;
        check_input(&expanded)?;
        expanded.as_slice()
    } else {
        bytes
    };
    let xml = std::str::from_utf8(xml).map_err(|error| error.to_string())?;
    // A drawing from another host must never resolve <image> against the
    // client's filesystem, including through an embedded sub-document.
    let mut options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    if xml.contains("<text") {
        // usvg starts without fonts. Reuse the platform's outline fonts for
        // labels, resolved once on a worker, not when painting a thumbnail.
        static FONTS: std::sync::LazyLock<Arc<usvg::fontdb::Database>> =
            std::sync::LazyLock::new(|| {
                use psess_gui_platform::appearance::{FontRequest, system_fonts};
                let fonts = system_fonts(&FontRequest::default());
                let mut db = usvg::fontdb::Database::new();
                for face in [
                    fonts.ui.regular,
                    fonts.ui.semibold,
                    fonts.ui.italic,
                    fonts.ui.bold_italic,
                    fonts.hangul.regular,
                    fonts.mono,
                ]
                .into_iter()
                .flatten()
                {
                    db.load_font_source(usvg::fontdb::Source::Binary(face.data));
                }
                if let Some(name) = fonts.ui_family_name {
                    db.set_sans_serif_family(&name);
                    db.set_serif_family(name);
                }
                if let Some(name) = fonts.mono_family_name {
                    db.set_monospace_family(name);
                }
                Arc::new(db)
            });
        options.fontdb = FONTS.clone();
        if let Some((family, _)) = options
            .fontdb
            .faces()
            .next()
            .and_then(|f| f.families.first())
        {
            options.font_family.clone_from(family);
        }
    }
    let tree = usvg::Tree::from_str(xml, &options).map_err(|error| error.to_string())?;
    let size = tree.size();
    let (w, h) = (size.width().max(1.0), size.height().max(1.0));
    let longer = w.max(h);
    let scale = scale(w, h).min(MAX_SIDE as f32 / longer);
    let pw = ((w * scale).ceil() as u32).clamp(1, MAX_SIDE);
    let ph = ((h * scale).ceil() as u32).clamp(1, MAX_SIDE);
    let mut pixmap = tiny_skia::Pixmap::new(pw, ph).ok_or("Invalid SVG size")?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut rgba = pixmap.take();
    // tiny-skia stores premultiplied alpha; textures take straight alpha.
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let a = pixel[3] as u32;
        if a > 0 && a < 255 {
            for channel in &mut pixel[..3] {
                *channel = ((*channel as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    Ok(Decoded {
        width: pw as usize,
        height: ph as usize,
        rgba,
    })
}

type DecodeJob = Box<dyn FnOnce() + Send>;

#[cfg(not(target_arch = "wasm32"))]
struct DecodeQueue {
    jobs: VecDeque<(u64, DecodeJob)>,
    next: u64,
    workers: usize,
}

/// Worker threads decoding images; started on first use and kept for the process.
#[cfg(not(target_arch = "wasm32"))]
const DECODE_WORKERS: usize = 2;
#[cfg(not(target_arch = "wasm32"))]
static DECODE_QUEUE: Mutex<DecodeQueue> = Mutex::new(DecodeQueue {
    jobs: VecDeque::new(),
    next: 0,
    workers: 0,
});
#[cfg(not(target_arch = "wasm32"))]
static DECODE_READY: Condvar = Condvar::new();

/// Queues decoding work behind earlier jobs; returns its tag for [`cancel_decode`].
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn spawn_decode(job: impl FnOnce() + Send + 'static) -> Result<u64, String> {
    let mut queue = DECODE_QUEUE.lock().unwrap();
    queue.next += 1;
    let tag = queue.next;
    if queue.workers < DECODE_WORKERS {
        match std::thread::Builder::new()
            .name("psess-image-decode".into())
            .spawn(decode_worker)
        {
            Ok(_) => queue.workers += 1,
            Err(error) if queue.workers == 0 => return Err(error.to_string()),
            Err(_) => {}
        }
    }
    queue.jobs.push_back((tag, Box::new(job)));
    drop(queue);
    DECODE_READY.notify_one();
    Ok(tag)
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    static NEXT_DECODE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static DECODE_JOBS: RefCell<HashMap<u64, DecodeJob>> = RefCell::default();
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn spawn_decode(job: impl FnOnce() + Send + 'static) -> Result<u64, String> {
    let tag = NEXT_DECODE.get() + 1;
    NEXT_DECODE.set(tag);
    DECODE_JOBS.with(|jobs| jobs.borrow_mut().insert(tag, Box::new(job)));
    if let Err(error) = crate::common::background::spawn("psess-image-decode", move || {
        let job = DECODE_JOBS.with(|jobs| jobs.borrow_mut().remove(&tag));
        if let Some(job) = job {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        }
    }) {
        cancel_decode(tag);
        return Err(error.to_string());
    }
    Ok(tag)
}

/// Drops a queued job that has not started; a running one finishes.
#[cfg(not(target_arch = "wasm32"))]
pub fn cancel_decode(tag: u64) {
    DECODE_QUEUE
        .lock()
        .unwrap()
        .jobs
        .retain(|(queued, _)| *queued != tag);
}

#[cfg(target_arch = "wasm32")]
pub fn cancel_decode(tag: u64) {
    DECODE_JOBS.with(|jobs| jobs.borrow_mut().remove(&tag));
}

#[cfg(not(target_arch = "wasm32"))]
fn decode_worker() {
    loop {
        let job = {
            let mut queue = DECODE_QUEUE.lock().unwrap();
            loop {
                if let Some((_, job)) = queue.jobs.pop_front() {
                    break job;
                }
                queue = DECODE_READY.wait(queue).unwrap();
            }
        };
        // A panicking decoder must not take the worker with it.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
    }
}

pub fn texture(cx: &mut Cx, decoded: &Decoded) -> Option<Texture> {
    ImageBuffer::new(&decoded.rgba, decoded.width, decoded.height)
        .ok()
        .map(|buffer| buffer.into_new_texture(cx))
}

/// A texture keyed by an owner key, decoded off-thread.
#[derive(Clone)]
pub enum ImageSlot {
    Decoding,
    Ready {
        texture: Texture,
        width: usize,
        height: usize,
    },
    Failed(String),
}

struct Job {
    key: String,
    id: u64,
    result: Result<ImageBuffer, String>,
    _work: Work,
}

struct Slot {
    state: ImageSlot,
    id: u64,
    decode: Option<u64>,
    last_used: u64,
    bytes: usize,
    retry_on_connect: bool,
}

#[derive(Default)]
struct Slots {
    entries: HashMap<String, Slot>,
    resources: Resources,
    clock: u64,
    bytes: usize,
}

struct Cache {
    receiver: ToUIReceiver<Job>,
    slots: Slots,
    submission_failed: bool,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache {
        receiver: ToUIReceiver::with_signal(crate::common::wake::FILES),
        slots: Slots::default(),
        submission_failed: false,
    });
}

const WEB_PREFIX: &str = "web\u{0}";
const MAX_IMAGES: usize = 1000;
const MAX_BYTES: usize = 100 << 20;

impl Slots {
    fn remove(&mut self, key: &str) {
        if let Some(slot) = self.entries.remove(key) {
            self.bytes -= slot.bytes;
            self.resources.remove(key);
            if let Some(tag) = slot.decode {
                cancel_decode(tag);
            }
        }
    }

    fn start(&mut self, key: &str) -> u64 {
        self.remove(key);
        self.clock += 1;
        self.entries.insert(
            key.to_owned(),
            Slot {
                state: ImageSlot::Decoding,
                id: self.clock,
                decode: None,
                last_used: self.clock,
                bytes: 0,
                retry_on_connect: false,
            },
        );
        self.evict(MAX_BYTES);
        self.clock
    }

    fn current(&self, key: &str, id: u64) -> bool {
        self.entries
            .get(key)
            .is_some_and(|slot| slot.id == id && matches!(slot.state, ImageSlot::Decoding))
    }

    fn settle(&mut self, key: &str, state: ImageSlot, retry_on_connect: bool) {
        let slot = self.entries.get_mut(key).unwrap();
        self.clock += 1;
        slot.last_used = self.clock;
        slot.decode = None;
        slot.retry_on_connect = retry_on_connect;
        slot.bytes = match &state {
            ImageSlot::Ready { width, height, .. } => width * height * 4,
            _ => 0,
        };
        self.bytes += slot.bytes;
        self.resources.settle(key, || metrics(&state));
        slot.state = state;
        self.evict(MAX_BYTES);
    }

    fn evict(&mut self, byte_limit: usize) {
        while self.entries.len() > MAX_IMAGES || self.bytes > byte_limit {
            let oldest = self
                .entries
                .iter()
                .filter(|(_, slot)| !matches!(slot.state, ImageSlot::Decoding))
                .filter(|(_, slot)| self.bytes <= byte_limit || slot.bytes != 0)
                .min_by_key(|(_, slot)| slot.last_used)
                .map(|(key, _)| key.clone());
            let Some(key) = oldest else { break };
            self.remove(&key);
        }
    }

    fn get(&mut self, key: &str) -> Option<&ImageSlot> {
        let slot = self.entries.get_mut(key)?;
        self.clock += 1;
        slot.last_used = self.clock;
        Some(&slot.state)
    }

    fn observe(&self, key: &str, changes: &Changes) -> std::rc::Rc<Resource> {
        self.resources.observe(key, changes, || {
            self.entries
                .get(key)
                .map_or(Metrics::Loading, |slot| metrics(&slot.state))
        })
    }
}

pub fn web_key(url: &str) -> String {
    format!("{WEB_PREFIX}{url}")
}

/// Reserved before a fetch, not after its bytes have entered the result queue.
pub(super) struct Fetch {
    id: u64,
    work: Work,
}

pub(super) fn begin_fetch(key: &str, retry_failed: bool) -> Option<Fetch> {
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(slot) = cache.slots.get(key)
            && !(retry_failed && matches!(slot, ImageSlot::Failed(_)))
        {
            return None;
        }
        let bytes = if key.starts_with(WEB_PREFIX) {
            MAX_BASE64_BYTES
        } else {
            IMAGE_MAX_BYTES
        };
        let work = Display::Markdown.reserve(bytes)?;
        let id = cache.slots.start(key);
        Some(Fetch { id, work })
    })
}

pub(super) fn abandon_fetch(key: &str, fetch: Fetch) {
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.slots.current(key, fetch.id) {
            cache.slots.remove(key);
            crate::common::wake::FILES.raise();
        }
    });
}

pub(super) fn finish_fetch(key: &str, fetch: Fetch, input: Result<Input, String>) {
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if !cache.slots.current(key, fetch.id) {
            return;
        }
        match input {
            Ok(input) => submit(&mut cache, key, fetch, input, Display::Markdown),
            Err(error) => {
                cache
                    .slots
                    .settle(key, ImageSlot::Failed(error), !key.starts_with(WEB_PREFIX))
            }
        }
    });
}

fn submit(cache: &mut Cache, key: &str, fetch: Fetch, input: Input, display: Display) {
    let sender = cache.receiver.sender();
    let job_key = key.to_owned();
    let Fetch { id, work } = fetch;
    let job = spawn_decode(move || {
        let result = std::panic::catch_unwind(|| {
            input.with_bytes(|bytes, mime| {
                let decoded = display.decode(bytes, mime)?;
                ImageBuffer::new(&decoded.rgba, decoded.width, decoded.height)
                    .map_err(|e| format!("{e:?}"))
            })
        })
        .unwrap_or_else(|_| Err("Invalid image data".to_owned()));
        let _ = sender.send(Job {
            key: job_key,
            id,
            result,
            _work: work,
        });
    });
    match job {
        Ok(tag) => cache.slots.entries.get_mut(key).unwrap().decode = Some(tag),
        Err(error) => {
            cache.slots.settle(key, ImageSlot::Failed(error), false);
            cache.submission_failed = true;
            crate::common::wake::FILES.raise();
        }
    }
}

fn request_input(key: &str, input: Input, bytes: usize, display: Display) {
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.slots.get(key).is_some() {
            return;
        }
        let limit = if matches!(input, Input::Inline(_)) {
            MAX_URI_BYTES
        } else {
            IMAGE_MAX_BYTES
        };
        if bytes > limit {
            cache.slots.start(key);
            cache
                .slots
                .settle(key, ImageSlot::Failed(TOO_LARGE.into()), false);
            return;
        }
        let Some(work) = display.reserve(bytes) else {
            return;
        };
        let id = cache.slots.start(key);
        submit(&mut cache, key, Fetch { id, work }, input, display);
    });
}

pub(super) fn request_file(key: &str, bytes: Arc<Vec<u8>>, mime: &str) {
    let len = bytes.len();
    request_input(
        key,
        Input::Bytes(bytes, mime.to_owned()),
        len,
        Display::File,
    );
}

pub(super) fn request_inline(key: &str, uri: &ImageUri) {
    request_input(
        key,
        Input::Inline(uri.clone()),
        uri.len(),
        Display::Markdown,
    );
}

pub fn slot(key: &str) -> Option<ImageSlot> {
    CACHE.with(|cache| cache.borrow_mut().slots.get(key).cloned())
}

fn metrics(slot: &ImageSlot) -> Metrics {
    match slot {
        ImageSlot::Ready { width, height, .. } => Metrics::Ready(*width, *height),
        ImageSlot::Decoding => Metrics::Loading,
        ImageSlot::Failed(error) => Metrics::Error(error.as_str().into()),
    }
}

pub(super) fn observe(key: &str, changes: &Changes) -> std::rc::Rc<Resource> {
    CACHE.with(|cache| cache.borrow().slots.observe(key, changes))
}

pub fn forget_prefix(prefix: &str) {
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let keys: Vec<_> = cache
            .slots
            .entries
            .keys()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect();
        for key in keys {
            cache.slots.remove(&key);
        }
    });
}

pub(super) fn forget_failed_reads() {
    CACHE.with(|cache| {
        let slots = &mut cache.borrow_mut().slots;
        slots.entries.retain(|key, slot| {
            if slot.retry_on_connect {
                slots.resources.remove(key);
            }
            !slot.retry_on_connect
        });
    });
}

/// Check the acquisition, not just the owner key, before allocating a texture.
pub fn poll(cx: &mut Cx) -> bool {
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let mut any = Work::retry(Consumer::Files);
        any |= std::mem::take(&mut cache.submission_failed);
        while let Ok(job) = cache.receiver.try_recv() {
            if !cache.slots.current(&job.key, job.id) {
                continue;
            }
            let slot = match job.result {
                Ok(buffer) => ImageSlot::Ready {
                    width: buffer.width,
                    height: buffer.height,
                    texture: buffer.into_new_texture(cx),
                },
                Err(error) => ImageSlot::Failed(error),
            };
            cache.slots.settle(&job.key, slot, false);
            any = true;
        }
        any
    })
}

/// The material icon name for a file name (Flutter `_rawFileIconSvg`).
pub fn file_icon_name(file_name: &str) -> &'static str {
    if let Some(index) = file_name.rfind('.')
        && index + 1 < file_name.len()
    {
        let extension = file_name[index + 1..].to_lowercase();
        if let Some((_, icon)) = EXTENSION_TO_ICON.iter().find(|(ext, _)| *ext == extension)
            && SVG_ICONS.iter().any(|(name, _)| name == icon)
        {
            return icon;
        }
    }
    "_default"
}

/// The icon texture for a file name; starts its decode on first use (the caller redraws once
/// [`poll`] reports arrivals).
pub fn file_icon(file_name: &str) -> Option<Texture> {
    let name = file_icon_name(file_name);
    let key = format!("icon:{name}");
    match slot(&key) {
        Some(ImageSlot::Ready { texture, .. }) => Some(texture),
        Some(_) => None,
        None => {
            let svg = SVG_ICONS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, svg)| *svg)
                .unwrap_or("");
            request_input(
                &key,
                Input::Bytes(Arc::new(svg.as_bytes().to_vec()), "image/svg+xml".into()),
                svg.len(),
                Display::Icon,
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn oversized_rasters_fail_at_the_header_even_for_a_tiny_fit() {
        // A complete 1x1 frame on an 8000x8000 GIF canvas would otherwise
        // require a 244 MiB output despite the miniature compressed body.
        let gif = b"GIF89a\x40\x1f\x40\x1f\x80\x00\x00\x00\x00\x00\xff\xff\xff\
                    \x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b";
        assert_eq!(
            decode_to_fit(gif, "image/gif", 16, 16).err().as_deref(),
            Some(TOO_LARGE)
        );
        // Valid PNG headers and chunk checksums, but only one compressed
        // pixel. Reject size, not truncated pixels, before decoding IDAT.
        for png in [
            "iVBORw0KGgoAAAANSUhEUgAAH0AAAB9ACAYAAAAG8a30AAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=",
            "iVBORw0KGgoAAAANSUhEUgAATiAAAAABCAYAAAA7tJ6OAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=",
        ] {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(png)
                .unwrap();
            assert_eq!(
                decode_to_fit(&bytes, "image/png", 16, 16).err().as_deref(),
                Some(TOO_LARGE)
            );
        }
    }

    #[test]
    fn read_svg_draws_vectors_without_loading_nested_documents() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 2 1">
            <path fill="red" d="M0 0H1V1H0Z"/>
            <image xlink:href="data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='1'%20height='1'%3E%3Crect%20width='1'%20height='1'/%3E%3C/svg%3E" x="1" width="1" height="1"/>
        </svg>"#;
        let (image, _) = decode_to_fit(svg, "image/svg+xml", 32, 16).unwrap();
        assert_eq!(&image.rgba[..4], &[255, 0, 0, 255]);
        assert_eq!(&image.rgba[31 * 4..32 * 4], &[0, 0, 0, 0]);
    }

    #[test]
    fn compressed_svg_preserves_the_requested_fit() {
        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="4"/>"#)
            .unwrap();
        let (image, full) = decode_to_fit(&gz.finish().unwrap(), "image/svg+xml", 32, 32).unwrap();
        assert_eq!((image.width, image.height, full), (32, 16, false));
    }

    #[test]
    fn full_quality_can_sharpen_a_fitted_raster() {
        let pixels = [255; 16 * 8 * 4];
        let png = psess_gui_platform::image::encode_rgba_png(16, 8, &pixels).unwrap();
        let (thumb, full) = decode_to_fit(&png, "", 4, 4).unwrap();
        assert_eq!((thumb.width, thumb.height, full), (4, 2, false));
        let (source, full) = decode_to_fit(&png, "", MAX_SIDE, MAX_SIDE).unwrap();
        assert_eq!((source.width, source.height, full), (16, 8, true));
        assert_eq!(source.rgba, pixels);
    }

    #[test]
    fn failed_web_images_retry_once_per_observer_and_after_eviction() {
        let key = web_key("host\0https://example.test/x");
        let first = begin_fetch(&key, true).unwrap();
        assert!(begin_fetch(&key, true).is_none());
        finish_fetch(&key, first, Err("no connection".into()));
        assert!(begin_fetch(&key, false).is_none());
        let retry = begin_fetch(&key, true).unwrap();
        abandon_fetch(&key, retry);
        let next = begin_fetch(&key, false).unwrap();
        abandon_fetch(&key, next);
    }

    #[test]
    fn local_and_web_textures_share_lru_and_late_jobs_cannot_replace_reopened_slots() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut slots = Slots::default();
        let local = "panel\0md\0local.png";
        let file = "other\0file\0full";
        let web = "web\0host\0image";
        for key in [local, file, web] {
            slots.start(key);
            let texture = ImageBuffer::new(&[255; 16], 2, 2)
                .unwrap()
                .into_new_texture(&mut cx);
            slots.settle(
                key,
                ImageSlot::Ready {
                    texture,
                    width: 2,
                    height: 2,
                },
                false,
            );
        }
        let held = slots.get(local).cloned();
        let changes = Changes::default();
        let measured = slots.observe(file, &changes);
        slots.evict(32);
        assert!(!slots.entries.contains_key(file));
        assert_eq!(measured.metrics(), Metrics::Ready(2, 2));
        assert!(!changes.take());
        assert_eq!(slots.bytes, 32);
        let _ = slots.get(web);
        slots.evict(16);
        assert!(!slots.entries.contains_key(local));
        assert!(matches!(
            held,
            Some(ImageSlot::Ready {
                width: 2,
                height: 2,
                ..
            })
        ));
        let old = slots.start(local);
        slots.remove(local);
        let current = slots.start(local);
        assert!(!slots.current(local, old));
        assert!(slots.current(local, current));
        slots.remove(web);
        assert_eq!(slots.bytes, 0);
    }
}
