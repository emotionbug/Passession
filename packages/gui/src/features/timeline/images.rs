//! Port of `markdown_image.dart`: assistant-message images. HTTP(S) uses core
//! host-origin admission and the selected connection transport; `data:` shares the worker queue,
//! workspace files are read through the host (SDK `read_file`). Decoding runs
//! off the GUI thread on the shared image workers; the texture is created on it.
//! Inline images decode at their displayed size; full-quality callers (lightbox,
//! avatars) decode up to the Files decoder's limit. SVGs (`data:` and
//! workspace files) render through resvg on desktop as flutter_svg did; an
//! image that cannot be read or decoded falls back to its alt text.

use super::links::is_absolute_file_path;
use crate::common::host_http::{IMAGE_MAX_BYTES, MAX_BASE64_BYTES};
pub use crate::features::files::images::ImageUri;
use crate::features::files::images::metrics::{Changes, Metrics, Resource, Resources};
use crate::features::files::images::{
    self as decoder, Consumer, Input, MAX_SIDE, WeakImageUri, Work,
};
use makepad_widgets::image_cache::ImageBuffer;
use makepad_widgets::*;
use psess_gui_core::{CoreEvent, CoreHandle, RequestId};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

/// acquisition-cache.ts: at most 500 acquisitions, least recently used first.
const CAPACITY: usize = 500;
/// Decoded pixels and original Read files share one least-recently-used budget.
const MAX_DECODED_BYTES: usize = 100 << 20;
/// Acquisitions fetching or decoding at once; later ones wait in first-sight order.
const MAX_ACTIVE: usize = 4;
/// Height of the Markdown image box (markdown/view.rs `image_bounds`).
const INLINE_MAX_HEIGHT: f64 = 320.0;

#[derive(Clone)]
pub enum ImageState {
    Loading,
    Ready {
        texture: Texture,
        width: usize,
        height: usize,
    },
    Failed,
    Error(String),
}

/// utils/assistant-image-source.ts AssistantImageSourceResolution.
#[derive(Clone, Debug, PartialEq)]
pub enum ImageSource<'a> {
    Direct(&'a str),
    File { cwd: String, path: String },
}

fn is_home_relative(path: &str) -> bool {
    path == "~" || path.starts_with("~/") || path.starts_with("~\\")
}

fn is_within(candidate: &str, root: &str) -> bool {
    let normalize = |value: &str| {
        let mut normalized = value.replace('\\', "/");
        let drive_root = normalized.len() <= 3 && normalized.as_bytes().get(1) == Some(&b':');
        if normalized != "/" && !drive_root {
            normalized = normalized.trim_end_matches('/').to_owned();
        }
        if normalized.len() >= 3
            && normalized.as_bytes()[1] == b':'
            && normalized.as_bytes()[2] == b'/'
        {
            let mut chars = normalized.chars();
            let first = chars.next().unwrap().to_ascii_uppercase();
            normalized = format!("{first}{}", chars.as_str());
        }
        normalized
    };
    let path = normalize(candidate);
    let base = normalize(root);
    if base == "/" {
        return path.starts_with('/');
    }
    path == base || path.starts_with(&format!("{base}/"))
}

/// resolveAssistantImageSource.
pub fn resolve_image_source<'a>(
    source: &'a str,
    workspace_root: Option<&str>,
) -> Option<ImageSource<'a>> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.split_once(':').is_some_and(|(scheme, _)| {
        ["http", "https", "data", "blob"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s))
    }) {
        return Some(ImageSource::Direct(trimmed));
    }
    let path_source = trimmed.split(['?', '#']).next().unwrap_or("");
    let path = if let Some(rest) = path_source.strip_prefix("file://") {
        let path = match rest.find('/') {
            Some(slash) => &rest[slash..],
            None => "",
        };
        let decoded = super::links::percent_decode(path).unwrap_or_else(|| path.to_owned());
        let bytes = decoded.as_bytes();
        if bytes.len() >= 4
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
            && bytes[3] == b'/'
        {
            decoded[1..].to_owned()
        } else {
            decoded
        }
    } else {
        super::links::percent_decode(path_source).unwrap_or_else(|| path_source.to_owned())
    };
    let path = path.trim().to_owned();
    let cwd = file_cwd(&path, workspace_root)?;
    Some(ImageSource::File { cwd, path })
}

pub(super) fn file_cwd(path: &str, workspace_root: Option<&str>) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    if is_home_relative(path) {
        return Some("~".into());
    }
    let root = workspace_root.unwrap_or("").trim();
    if !is_absolute_file_path(path) {
        return is_absolute_file_path(root).then(|| root.to_owned());
    }
    if is_absolute_file_path(root) && is_within(path, root) {
        return Some(root.to_owned());
    }
    let bytes = path.as_bytes();
    if path.starts_with('/') {
        Some("/".to_owned())
    } else if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        Some(format!("{}/", &path[..2]))
    } else if let Some(rest) = path.strip_prefix("\\\\") {
        let mut parts = rest.splitn(3, '\\');
        match (parts.next(), parts.next()) {
            (Some(server), Some(share)) if !server.is_empty() && !share.is_empty() => {
                Some(format!("\\\\{server}\\{share}"))
            }
            _ => None,
        }
    } else {
        None
    }
}

fn is_svg(source: &str) -> bool {
    let source = source.trim();
    if source
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("data:"))
    {
        const SVG: &str = "data:image/svg+xml";
        return source
            .get(..SVG.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(SVG));
    }
    let path = source.split(['?', '#']).next().unwrap_or("");
    path.get(path.len().saturating_sub(4)..)
        .is_some_and(|s| s.eq_ignore_ascii_case(".svg"))
}

/// The pixel box an acquisition decodes into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fit {
    width: u32,
    height: u32,
}

impl Fit {
    /// Full quality (lightbox, avatars): the Files decoder's own limit.
    const FULL: Fit = Fit {
        width: MAX_SIDE,
        height: MAX_SIDE,
    };

    /// The inline Markdown box, `width` by the 320px height, in physical pixels; rounded
    /// up so small width changes reuse the decode.
    fn inline(width: f64, dpi: f64) -> Fit {
        let side = |logical: f64, step: u32| {
            let pixels = (logical.max(1.0) * dpi).ceil() as u32;
            pixels
                .div_ceil(step)
                .saturating_mul(step)
                .clamp(1, MAX_SIDE)
        };
        Fit {
            width: side(width, 256),
            height: side(INLINE_MAX_HEIGHT, 64),
        }
    }

    fn covers(self, other: Fit) -> bool {
        self.width >= other.width && self.height >= other.height
    }

    fn union(self, other: Fit) -> Fit {
        Fit {
            width: self.width.max(other.width),
            height: self.height.max(other.height),
        }
    }
}

struct Decoded {
    key: String,
    id: u64,
    fit: Fit,
    /// The pixels, and whether they are the source's full resolution.
    result: Result<(ImageBuffer, bool), String>,
    _work: Option<Work>,
}

/// The operation and its correlated response share a single mailbox; no
/// binary payload passes through JSON or survives a dropped request owner.
struct FileRead {
    key: String,
    id: u64,
    capture: bool,
    work: Work,
    result: Arc<Mutex<Option<Input>>>,
}

#[derive(Clone)]
struct Original {
    bytes: Arc<Vec<u8>>,
    mime: String,
}

struct Entry {
    state: ImageState,
    /// Re-render this call's preview from the same bytes even if the host
    /// file changes between painting the row and tapping it.
    original: Option<Original>,
    /// Texture and retained source bytes of a ready image.
    bytes: usize,
    last_used: u64,
    /// The box a ready image was decoded for while a larger box would sharpen it;
    /// `None` for full-resolution pixels or once a larger decode failed.
    fit: Option<Fit>,
}

/// Where an acquisition's bytes come from.
enum Source {
    Data(ImageUri),
    Original(Original),
    Http {
        core: CoreHandle,
        host: String,
        uri: String,
    },
    File {
        core: CoreHandle,
        host: String,
        cwd: String,
        path: String,
        capture: bool,
    },
}

struct Queued {
    key: String,
    fit: Fit,
    source: Source,
    work: Work,
}

/// A started acquisition; responses and decodes of any other `id` are stale.
struct Active {
    id: u64,
    fit: Fit,
    /// The submitted decode, cancelled if the key leaves the cache first.
    decode: Option<u64>,
}

struct HttpImage {
    key: String,
    id: u64,
    core: CoreHandle,
    work: Work,
}

#[derive(Default)]
struct Images {
    entries: HashMap<String, Entry>,
    resources: Resources,
    /// Use clock ordering entries for least-recently-used eviction.
    tick: u64,
    /// Texture and retained source bytes of every ready entry.
    bytes: usize,
    /// Acquisitions waiting for an active slot, in first-sight order.
    queued: VecDeque<Queued>,
    active: HashMap<String, Active>,
    next_id: u64,
    http: HashMap<RequestId, HttpImage>,
    operations: HashMap<RequestId, FileRead>,
    finished: Arc<Mutex<Vec<Decoded>>>,
    /// Changes when measurements may need a fresh image lookup. Inserting
    /// a placeholder alone does not invalidate already measured geometry.
    version: u64,
    generations: HashMap<String, Option<u64>>,
    /// Draw lists that drew each still-loading key; its outcome repaints them.
    waiting: HashMap<String, Vec<DrawListId>>,
    /// Owners of loading keys evicted (possibly mid-draw), repainted by `handle_event`
    /// so they acquire again.
    retry: Vec<DrawListId>,
    /// Retry budget pressure only on a release, not on every GUI event.
    blocked: Vec<DrawListId>,
}

thread_local! {
    static IMAGES: std::cell::RefCell<Images> = std::cell::RefCell::new(Images::default());
}

pub fn version() -> u64 {
    IMAGES.with(|i| i.borrow().version)
}

pub(super) fn generation(host: &str) -> Option<u64> {
    IMAGES.with(|i| i.borrow().generations.get(host).copied().flatten())
}

fn host_generations(state: &serde_json::Value) -> HashMap<String, Option<u64>> {
    let mut generations = HashMap::new();
    for host in state["hosts"].as_array().into_iter().flatten() {
        let generation = host["httpGeneration"].as_u64();
        for id in [host["serverId"].as_str(), host["config"]["id"].as_str()]
            .into_iter()
            .flatten()
            .chain(
                host["connections"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|config| config["id"].as_str()),
            )
        {
            generations.insert(id.to_string(), generation);
        }
    }
    generations
}

fn http_cache_key(host: &str, generation: Option<u64>, uri: &str) -> String {
    format!("http:{host}\0{generation:?}\0{uri}")
}

/// Invalidate before dispatching responses: a prior route must not satisfy the
/// same URL after a normal/tailnet switch, reconfiguration or account change.
/// Owners still waiting on a dropped route repaint to acquire through the new one.
pub fn sync_hosts(cx: &mut Cx, state: &serde_json::Value) {
    IMAGES.with(|cell| {
        let images = &mut *cell.borrow_mut();
        let generations = host_generations(state);
        let changed: Vec<String> = images
            .generations
            .iter()
            .filter(|(host, generation)| generations.get(*host) != Some(*generation))
            .map(|(host, _)| host.clone())
            .collect();
        for host in changed {
            let prefix = format!("http:{host}\0");
            let keys: Vec<String> = images
                .entries
                .keys()
                .filter(|key| key.starts_with(&prefix))
                .cloned()
                .collect();
            for key in keys {
                forget(images, &key);
            }
            images.waiting.retain(|key, owners| {
                if !key.starts_with(&prefix) {
                    return true;
                }
                for owner in owners.drain(..) {
                    cx.redraw_list(owner);
                }
                false
            });
            images.version = images.version.wrapping_add(1);
        }
        images.generations = generations;
        pump(images);
    });
}

/// Queues the decode on the shared image workers; returns its tag.
fn submit_decode(
    finished: &Arc<Mutex<Vec<Decoded>>>,
    key: &str,
    id: u64,
    fit: Fit,
    input: Input,
    work: Work,
) -> Option<u64> {
    let output = finished.clone();
    let job_key = key.to_owned();
    let started = decoder::spawn_decode(move || {
        let result =
            std::panic::catch_unwind(|| input.with_bytes(|bytes, mime| decode(bytes, mime, fit)))
                .unwrap_or_else(|_| Err("Image decoding failed".into()));
        output.lock().unwrap().push(Decoded {
            key: job_key,
            id,
            fit,
            result,
            _work: Some(work),
        });
        crate::common::wake::TIMELINE_IMAGES.raise();
    });
    match started {
        Ok(tag) => Some(tag),
        Err(error) => {
            finished.lock().unwrap().push(Decoded {
                key: key.to_owned(),
                id,
                fit,
                result: Err(error),
                _work: None,
            });
            crate::common::wake::TIMELINE_IMAGES.raise();
            None
        }
    }
}

/// image-decoding.ts: an image counts only once it decodes to positive
/// dimensions. Raster formats and SVG (rendered by resvg, as flutter_svg
/// draws `SvgPicture.memory` on desktop) share the Files decoder: rasters
/// shrink into `fit`, SVGs rasterize to fill it so they stay crisp.
fn decode(bytes: &[u8], mime: &str, fit: Fit) -> Result<(ImageBuffer, bool), String> {
    let (decoded, full) = decoder::decode_to_fit(bytes, mime, fit.width, fit.height)?;
    if decoded.width == 0 || decoded.height == 0 {
        return Err("Image has no decodable dimensions".into());
    }
    let buffer = ImageBuffer::new(&decoded.rgba, decoded.width, decoded.height)
        .map_err(|e| format!("{e:?}"))?;
    Ok((buffer, full))
}

fn touch(images: &mut Images) -> u64 {
    images.tick += 1;
    images.tick
}

/// Drops `key` with whatever acquisition it has queued or running. Its waiting
/// owners stay for the caller to repaint.
fn forget(images: &mut Images, key: &str) {
    if let Some(entry) = images.entries.remove(key) {
        images.bytes -= entry.bytes;
        images.resources.remove(key);
    }
    images.queued.retain(|queued| queued.key != key);
    if let Some(active) = images.active.remove(key) {
        if let Some(tag) = active.decode {
            decoder::cancel_decode(tag);
        }
        images.http.retain(|id, request| {
            if request.key != key {
                return true;
            }
            request.core.cancel_request(id);
            false
        });
    }
}

/// Evicts least recently used entries beyond [`CAPACITY`], then ready images
/// until the decoded bytes fit [`MAX_DECODED_BYTES`]; `keep` always stays.
fn evict(images: &mut Images, keep: &str) {
    loop {
        let over_count = images.entries.len() > CAPACITY;
        if !over_count && images.bytes <= MAX_DECODED_BYTES {
            break;
        }
        let victim = images
            .entries
            .iter()
            .filter(|(key, entry)| key.as_str() != keep && (over_count || entry.bytes > 0))
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone());
        let Some(victim) = victim else {
            break;
        };
        images.version = images.version.wrapping_add(1);
        forget(images, &victim);
        if let Some(owners) = images.waiting.remove(&victim) {
            images.retry.extend(owners);
            crate::common::wake::TIMELINE_IMAGES.raise();
        }
    }
}

/// Stores a settled acquisition and repaints only the draw lists that showed it loading.
fn settle(
    cx: &mut Cx,
    images: &mut Images,
    key: &str,
    state: ImageState,
    bytes: usize,
    fit: Option<Fit>,
) {
    let last_used = touch(images);
    images.resources.settle(key, || state.metrics());
    let original = images.entries.remove(key).and_then(|previous| {
        images.bytes -= previous.bytes;
        previous.original.filter(|_| fit.is_some())
    });
    let bytes = bytes + original.as_ref().map_or(0, |file| file.bytes.len());
    images.entries.insert(
        key.to_owned(),
        Entry {
            state,
            original,
            bytes,
            last_used,
            fit,
        },
    );
    images.bytes += bytes;
    images.version = images.version.wrapping_add(1);
    evict(images, key);
    for owner in images.waiting.remove(key).into_iter().flatten() {
        cx.redraw_list(owner);
    }
}

/// A failed acquisition settles as `state`, unless it was sharpening a ready
/// image: that stays as decoded and is not acquired again.
fn settle_failure(cx: &mut Cx, images: &mut Images, key: &str, state: ImageState) {
    if let Some(entry) = images.entries.get_mut(key)
        && matches!(entry.state, ImageState::Ready { .. })
    {
        entry.fit = None;
        if let Some(original) = entry.original.take() {
            entry.bytes -= original.bytes.len();
            images.bytes -= original.bytes.len();
        }
        images.waiting.remove(key);
        return;
    }
    settle(cx, images, key, state, 0, None);
}

/// Records the draw list showing `key`'s placeholder, repainted once it settles.
fn wait(owner: Option<DrawListId>, images: &mut Images, key: &str) {
    let Some(owner) = owner else {
        return;
    };
    if let Some(owners) = images.waiting.get_mut(key) {
        if !owners.contains(&owner) {
            owners.push(owner);
        }
    } else {
        images.waiting.insert(key.to_owned(), vec![owner]);
    }
}

/// What acquiring `resolved` takes; `Err` is the state shown without acquiring
/// (`Loading` until a core exists).
fn acquisition(
    resolved: ImageSource<'_>,
    source: &ImageUri,
    core: Option<&CoreHandle>,
    host_id: &str,
) -> Result<Source, ImageState> {
    match resolved {
        ImageSource::Direct(uri) => {
            if source.inline_key().is_some() {
                return Ok(Source::Data(source.clone()));
            }
            let Some(core) = core else {
                return Err(ImageState::Loading);
            };
            Ok(Source::Http {
                core: core.clone(),
                host: host_id.to_owned(),
                uri: uri.to_owned(),
            })
        }
        ImageSource::File { cwd, path } => {
            let Some(core) = core else {
                return Err(ImageState::Loading);
            };
            Ok(Source::File {
                core: core.clone(),
                host: host_id.to_owned(),
                cwd,
                path,
                capture: source.read_id().is_some(),
            })
        }
    }
}

/// Do not put unaccounted payloads into the FIFO. Temporary pressure is
/// retried on the owner's next paint after a permit is released.
fn reserve(
    images: &mut Images,
    owner: Option<DrawListId>,
    source: &Source,
    fit: Fit,
) -> Option<Work> {
    let bytes = match source {
        Source::Data(uri) => uri.len(),
        Source::Original(file) => file.bytes.len(),
        Source::Http { .. } => MAX_BASE64_BYTES,
        Source::File { .. } => IMAGE_MAX_BYTES,
    };
    let work = Work::reserve(Consumer::Timeline, bytes, fit.width, fit.height);
    if work.is_none()
        && let Some(owner) = owner
        && !images.blocked.contains(&owner)
    {
        images.blocked.push(owner);
    }
    work
}

/// Starts queued acquisitions while fewer than [`MAX_ACTIVE`] fetch or decode.
fn pump(images: &mut Images) {
    while images.active.len() < MAX_ACTIVE {
        let Some(Queued {
            key,
            fit,
            source,
            work,
        }) = images.queued.pop_front()
        else {
            break;
        };
        images.next_id += 1;
        let id = images.next_id;
        let decode = match source {
            Source::Data(uri) => {
                submit_decode(&images.finished, &key, id, fit, Input::Inline(uri), work)
            }
            Source::Original(file) => submit_decode(
                &images.finished,
                &key,
                id,
                fit,
                Input::Bytes(file.bytes, file.mime),
                work,
            ),
            Source::Http { core, host, uri } => {
                let request_id = core.host_http_get(&host, &uri, IMAGE_MAX_BYTES);
                images.http.insert(
                    request_id,
                    HttpImage {
                        key: key.clone(),
                        id,
                        core,
                        work,
                    },
                );
                None
            }
            Source::File {
                core,
                host,
                cwd,
                path,
                capture,
            } => {
                let result = Arc::new(Mutex::new(None));
                let output = result.clone();
                let request = core.operation(&host, move |client| async move {
                    let file = client
                        .read_file(
                            &cwd,
                            &path,
                            IMAGE_MAX_BYTES,
                            psess_client::RequestOptions::default(),
                        )
                        .await?;
                    // The mime travels with the bytes so an SVG decodes as one.
                    let mime = if path.rsplit_once('.').is_some_and(|(_, ext)| {
                        ext.eq_ignore_ascii_case("svg") || ext.eq_ignore_ascii_case("svgz")
                    }) {
                        "image/svg+xml".to_owned()
                    } else {
                        file.metadata
                            .mime
                            .split(';')
                            .next()
                            .unwrap_or("")
                            .trim()
                            .to_owned()
                    };
                    *output.lock().unwrap() = Some(Input::Bytes(Arc::new(file.bytes.into()), mime));
                    Ok(serde_json::Value::Null)
                });
                images.operations.insert(
                    request,
                    FileRead {
                        key: key.clone(),
                        id,
                        capture,
                        work,
                        result,
                    },
                );
                None
            }
        };
        images.active.insert(key, Active { id, fit, decode });
    }
}

/// Whether `id` is the acquisition `key` is still waiting for.
fn current(images: &Images, key: &str, id: u64) -> bool {
    images.active.get(key).is_some_and(|active| active.id == id)
}

/// Fetched bytes of the current acquisition go to the image workers.
fn start_decode(images: &mut Images, key: &str, id: u64, input: Input, work: Work) {
    let Some(active) = images.active.get_mut(key).filter(|active| active.id == id) else {
        return;
    };
    active.decode = submit_decode(&images.finished, key, id, active.fit, input, work);
}

/// The current acquisition of `key` failed to fetch.
fn fetch_failed(cx: &mut Cx, images: &mut Images, key: &str, id: u64, state: ImageState) {
    if !current(images, key, id) {
        return;
    }
    images.active.remove(key);
    settle_failure(cx, images, key, state);
}

/// The state of one assistant image occurrence at full quality (lightbox,
/// avatars), starting its acquisition on first sight. `occurrence` scopes file
/// reads to the rendered message. A `Loading` records the explicit owner
/// (including during dry measurement), or the current draw list for callers
/// without a retained row.
pub fn image(
    cx: &mut Cx2d,
    core: Option<&CoreHandle>,
    host_id: &str,
    workspace_root: Option<&str>,
    source: &str,
    occurrence: &str,
    owner: Option<DrawListId>,
) -> ImageState {
    if source.len() > decoder::MAX_URI_BYTES {
        return ImageState::Error(decoder::too_large());
    }
    original_image(
        cx,
        core,
        host_id,
        workspace_root,
        &ImageUri::from(source),
        occurrence,
        owner,
    )
}

/// Full resolution using the same immutable identity as a painted thumbnail.
pub fn original_image(
    cx: &mut Cx2d,
    core: Option<&CoreHandle>,
    host_id: &str,
    workspace_root: Option<&str>,
    source: &ImageUri,
    occurrence: &str,
    owner: Option<DrawListId>,
) -> ImageState {
    acquire(
        cx,
        core,
        host_id,
        workspace_root,
        source,
        occurrence,
        owner,
        Fit::FULL,
    )
}

/// [`image`] for an inline Markdown image fit inside `width` logical pixels by
/// the 320px box: decodes at that size times the display scale, and again only
/// when a larger box needs more pixels (the sharper decode replaces the shown
/// one when it lands).
#[allow(clippy::too_many_arguments)]
pub fn fitted_image(
    cx: &mut Cx2d,
    core: Option<&CoreHandle>,
    host_id: &str,
    workspace_root: Option<&str>,
    source: &ImageUri,
    occurrence: &str,
    owner: Option<DrawListId>,
    width: f64,
) -> ImageState {
    let dpi = if cx.inside_pass() {
        cx.current_dpi_factor()
    } else {
        2.0
    };
    acquire(
        cx,
        core,
        host_id,
        workspace_root,
        source,
        occurrence,
        owner,
        Fit::inline(width, dpi),
    )
}

#[allow(clippy::too_many_arguments)]
fn acquire(
    cx: &mut Cx2d,
    core: Option<&CoreHandle>,
    host_id: &str,
    workspace_root: Option<&str>,
    source: &ImageUri,
    occurrence: &str,
    owner: Option<DrawListId>,
    fit: Fit,
) -> ImageState {
    let owner = owner.or_else(|| cx.get_current_draw_list_id());
    match resolve(host_id, workspace_root, source, occurrence) {
        Ok(image) => request(image, core, host_id, owner, fit),
        Err(state) => state,
    }
}

impl ImageState {
    fn metrics(&self) -> Metrics {
        match self {
            Self::Loading => Metrics::Loading,
            Self::Ready { width, height, .. } => Metrics::Ready(*width, *height),
            Self::Failed => Metrics::Alt,
            Self::Error(error) => Metrics::Error(error.as_str().into()),
        }
    }
}

struct Resolved<'a> {
    key: Cow<'a, str>,
    source: &'a ImageUri,
    resolved: ImageSource<'a>,
}

fn resolve<'a>(
    host_id: &str,
    workspace_root: Option<&str>,
    source: &'a ImageUri,
    occurrence: &str,
) -> Result<Resolved<'a>, ImageState> {
    if source.len() > decoder::MAX_URI_BYTES {
        return Err(ImageState::Error(decoder::too_large()));
    }
    if let Some(call) = source.read_id() {
        let cwd = file_cwd(source, workspace_root).ok_or(ImageState::Failed)?;
        return Ok(Resolved {
            key: Cow::Owned(format!("read:{host_id}\0{call}\0{cwd}\0{}", &**source)),
            source,
            resolved: ImageSource::File {
                cwd,
                path: source.to_string(),
            },
        });
    }
    let svg = is_svg(source);
    if svg && super::paint::MOBILE {
        return Err(ImageState::Failed);
    }
    let resolved = resolve_image_source(source, workspace_root).ok_or(ImageState::Failed)?;
    let key = match &resolved {
        ImageSource::Direct(uri) => {
            if let Some(identity) = source.inline_key() {
                Cow::Borrowed(identity)
            } else {
                // Unsupported sources need their alt run even in dry layout.
                let scheme = uri.split_once(':').map_or("", |(scheme, _)| scheme);
                if svg
                    || !(scheme.eq_ignore_ascii_case("http")
                        || scheme.eq_ignore_ascii_case("https"))
                {
                    return Err(ImageState::Failed);
                }
                Cow::Owned(http_cache_key(host_id, generation(host_id), uri))
            }
        }
        ImageSource::File { cwd, path } => {
            Cow::Owned(format!("{host_id}\u{0}{occurrence}\u{0}{cwd}\u{0}{path}"))
        }
    };
    Ok(Resolved {
        key,
        source,
        resolved,
    })
}

/// Measurement and clipped gallery tiles must not fetch or keep files hot.
pub(super) fn cached_read(
    host_id: &str,
    workspace_root: Option<&str>,
    source: &ImageUri,
) -> ImageState {
    let resolved = match resolve(host_id, workspace_root, source, "") {
        Ok(resolved) => resolved,
        Err(state) => return state,
    };
    IMAGES.with(|cell| {
        cell.borrow()
            .entries
            .get(resolved.key.as_ref())
            .map_or(ImageState::Loading, |entry| entry.state.clone())
    })
}

/// A document retains only sizes/errors, not textures, encoded bytes or permits.
#[derive(Default)]
pub(super) struct InlineImages {
    resources: HashMap<Rc<str>, (Rc<Resource>, WeakImageUri)>,
    changes: Changes,
}

impl InlineImages {
    pub(super) fn prune(&mut self) {
        self.resources.retain(|_, (_, uri)| uri.upgrade().is_some());
    }

    pub(super) fn changed(&self) -> bool {
        self.changes.take()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn measure(
        &mut self,
        cx: &Cx2d,
        core: Option<&CoreHandle>,
        host_id: &str,
        workspace_root: Option<&str>,
        source: &ImageUri,
        occurrence: &str,
        owner: Option<DrawListId>,
        width: f64,
        visible: impl FnOnce(&Metrics) -> bool,
    ) -> (Metrics, Option<Texture>) {
        let image = match resolve(host_id, workspace_root, source, occurrence) {
            Ok(image) => image,
            Err(state) => return (state.metrics(), None),
        };
        let metrics = if let Some((resource, _)) = self.resources.get(image.key.as_ref()) {
            resource.metrics()
        } else {
            let resource = IMAGES.with(|cell| {
                let images = cell.borrow();
                images.resources.observe(&image.key, &self.changes, || {
                    images
                        .entries
                        .get(image.key.as_ref())
                        .map_or(Metrics::Loading, |entry| entry.state.metrics())
                })
            });
            let metrics = resource.metrics();
            self.resources
                .insert(resource.key.clone(), (resource, source.downgrade()));
            metrics
        };
        let texture = if visible(&metrics) {
            let dpi = if cx.inside_pass() {
                cx.current_dpi_factor()
            } else {
                2.0
            };
            match request(image, core, host_id, owner, Fit::inline(width, dpi)) {
                ImageState::Ready { texture, .. } => Some(texture),
                _ => None,
            }
        } else {
            None
        };
        (metrics, texture)
    }
}

fn request(
    image: Resolved<'_>,
    core: Option<&CoreHandle>,
    host_id: &str,
    owner: Option<DrawListId>,
    fit: Fit,
) -> ImageState {
    let Resolved {
        key,
        source,
        resolved,
    } = image;
    IMAGES.with(|cell| {
        let images = &mut *cell.borrow_mut();
        let last_used = touch(images);
        if let Some(entry) = images.entries.get_mut(key.as_ref()) {
            entry.last_used = last_used;
            let state = entry.state.clone();
            let sharper = match (&state, entry.fit) {
                (ImageState::Ready { .. }, Some(decoded)) if !decoded.covers(fit) => {
                    Some(decoded.union(fit))
                }
                _ => None,
            };
            if matches!(state, ImageState::Loading) {
                wait(owner, images, &key);
                return state;
            }
            if let Some(sharper) = sharper {
                if images.active.contains_key(key.as_ref())
                    || images.queued.iter().any(|queued| queued.key == key)
                {
                    wait(owner, images, &key);
                } else if let Ok(source) = entry.original.as_ref().map_or_else(
                    || acquisition(resolved, source, core, host_id),
                    |file| Ok(Source::Original(file.clone())),
                ) && let Some(work) = reserve(images, owner, &source, sharper)
                {
                    wait(owner, images, &key);
                    images.queued.push_back(Queued {
                        key: key.into_owned(),
                        fit: sharper,
                        source,
                        work,
                    });
                    pump(images);
                }
            }
            return state;
        }
        let source = match acquisition(resolved, source, core, host_id) {
            Ok(source) => source,
            Err(state) => return state,
        };
        let Some(work) = reserve(images, owner, &source, fit) else {
            return ImageState::Loading;
        };
        let key = key.into_owned();
        // A new acquisition shows the placeholder its requester already drew.
        images.entries.insert(
            key.clone(),
            Entry {
                state: ImageState::Loading,
                original: None,
                bytes: 0,
                last_used,
                fit: None,
            },
        );
        evict(images, &key);
        wait(owner, images, &key);
        images.queued.push_back(Queued {
            key,
            fit,
            source,
            work,
        });
        pump(images);
        ImageState::Loading
    })
}

/// Module hook: finished decodes and core-admitted HTTP/file reads. A settled
/// image repaints only the draw lists that showed it loading, so their pane measures
/// the visible rows again (a completed decode replaces the Markdown loading
/// placeholder with the raster's aspect-ratio height, including images in table
/// cells). Responses that only start a decode, and decodes of keys no longer
/// cached, repaint nothing.
pub(crate) fn handle_event(cx: &mut Cx, event: &Event, events: &[CoreEvent]) {
    IMAGES.with(|cell| {
        let images = &mut *cell.borrow_mut();
        if !images.blocked.is_empty() && Work::retry(Consumer::Timeline) {
            images.version = images.version.wrapping_add(1);
            images.retry.append(&mut images.blocked);
        }
        for owner in images.retry.drain(..) {
            cx.redraw_list(owner);
        }
        for response in events {
            if images.http.is_empty() && images.operations.is_empty() {
                break;
            }
            let CoreEvent::Response {
                request_id: request,
                result,
                ..
            } = response
            else {
                continue;
            };
            if let Some(http) = images.http.remove(request) {
                let body = result
                    .as_ref()
                    .map_err(|e| e.message.clone())
                    .and_then(crate::common::host_http::image_body);
                match body {
                    Ok(body) => {
                        start_decode(images, &http.key, http.id, Input::Http(body), http.work)
                    }
                    Err(error) => {
                        fetch_failed(cx, images, &http.key, http.id, ImageState::Error(error))
                    }
                }
                continue;
            }
            let Some(read) = images.operations.remove(request) else {
                continue;
            };
            let input = result
                .as_ref()
                .ok()
                .and_then(|_| read.result.lock().unwrap().take());
            match input {
                Some(input) => {
                    if read.capture
                        && current(images, &read.key, read.id)
                        && let Input::Bytes(bytes, mime) = &input
                        && let Some(entry) = images.entries.get_mut(&read.key)
                    {
                        // Work accounts for the input until the decode settles.
                        entry.original = Some(Original {
                            bytes: bytes.clone(),
                            mime: mime.clone(),
                        });
                    }
                    start_decode(images, &read.key, read.id, input, read.work);
                }
                None => fetch_failed(cx, images, &read.key, read.id, ImageState::Failed),
            }
        }
        if let Event::Signal = event {
            let finished = std::mem::take(&mut *images.finished.lock().unwrap());
            for done in finished {
                if !current(images, &done.key, done.id) {
                    continue;
                }
                images.active.remove(&done.key);
                match done.result {
                    Ok((buffer, full)) => {
                        let (width, height) = (buffer.width, buffer.height);
                        let fit = (!full && !done.fit.covers(Fit::FULL)).then_some(done.fit);
                        let state = ImageState::Ready {
                            texture: buffer.into_new_texture(cx),
                            width,
                            height,
                        };
                        settle(cx, images, &done.key, state, width * height * 4, fit);
                    }
                    Err(error) => {
                        let state = decoder::display_error(&error)
                            .map_or(ImageState::Failed, ImageState::Error);
                        settle_failure(cx, images, &done.key, state);
                    }
                }
            }
        }
        pump(images);
    });
}

#[cfg(test)]
mod http_tests {
    use super::*;

    #[test]
    fn host_http_cache_isolates_connection_generations_and_host_aliases() {
        let state = serde_json::json!({"hosts": [{
            "serverId": "daemon", "config": {"id": "active"},
            "connections": [{"id": "normal"}, {"id": "embedded"}],
            "httpGeneration": 42, "connectionGeneration": 99
        }]});
        let generations = host_generations(&state);
        for id in ["daemon", "active", "normal", "embedded"] {
            assert_eq!(generations.get(id), Some(&Some(42)));
        }
        let uri = "http://same-host/image.png";
        assert_ne!(
            http_cache_key("daemon", Some(41), uri),
            http_cache_key("daemon", Some(42), uri)
        );
        assert_ne!(
            http_cache_key("other", Some(42), uri),
            http_cache_key("daemon", Some(42), uri)
        );
    }

    #[test]
    fn eval_sources_decode_host_paths_and_preserve_case_sensitive_inline_bytes() {
        assert_eq!(
            resolve_image_source("file:///tmp/a%20b%23c%25.png", Some("/work")),
            Some(ImageSource::File {
                cwd: "/".into(),
                path: "/tmp/a b#c%.png".into()
            })
        );
        assert!(is_svg("DATA:IMAGE/SVG+XML;base64,PHN2Zy8+"));
        assert!(!is_svg("data:image/png;base64,AQIDBA=="));
        let uri = ImageUri::from("DATA:IMAGE/PNG;BASE64,AQIDBA==");
        let inline = resolve_image_source(&uri, None).unwrap();
        let Ok(Source::Data(queued)) = acquisition(inline, &uri, None, "") else {
            panic!("expected an inline PNG source")
        };
        assert_eq!(queued.as_ptr(), uri.as_ptr());
        let (bytes, mime) = Input::Inline(queued)
            .with_bytes(|bytes, mime| Ok((bytes.to_vec(), mime.to_owned())))
            .unwrap();
        assert_eq!(
            (bytes.as_slice(), mime.as_str()),
            (&[1, 2, 3, 4][..], "image/png")
        );
    }

    #[test]
    fn read_media_is_literal_and_scoped_to_host_workspace_and_call_not_group() {
        let file = "assets/100%20#chart.svg";
        let source = ImageUri::read(file, "read:agent:call".into());
        let key = |host: &str, cwd: &str, source: &ImageUri, row: &str| {
            let Ok(resolved) = resolve(host, Some(cwd), source, row) else {
                panic!("expected a host file")
            };
            assert_eq!(
                resolved.resolved,
                ImageSource::File {
                    cwd: cwd.into(),
                    path: file.into()
                }
            );
            resolved.key.into_owned()
        };
        let first = key("a", "/repo", &source, "group");
        assert_eq!(first, key("a", "/repo", &source, "sheet"));
        assert_ne!(first, key("b", "/repo", &source, "group"));
        assert_ne!(first, key("a", "/other", &source, "group"));
        let later = ImageUri::read(file, "read:agent:later".into());
        assert_ne!(first, key("a", "/repo", &later, "group"));
        assert!(resolve("a", None, &source, "group").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_zoom_renders_the_captured_drawing_without_a_second_file_read() {
        use super::super::markdown::view::font_epoch_tests::with_native_draw;
        with_native_draw(|cx, _, _| {
            let source = ImageUri::read("/host/chart.svg", "read:zoom".into());
            let Ok(resolved) = resolve("host", None, &source, "group") else {
                panic!("expected a host image")
            };
            let key = resolved.key.into_owned();
            let bytes = Arc::new(
                br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 1">
                    <path d="M0 0H32V1H0Z" fill="red"/>
                </svg>"#
                    .to_vec(),
            );
            let mime = "image/svg+xml";
            let fit = Fit {
                width: 64,
                height: 64,
            };
            let (thumb, _) = decode(&bytes, mime, fit).unwrap();
            assert_eq!((thumb.width, thumb.height), (64, 2));
            IMAGES.with(|cell| {
                let mut images = cell.borrow_mut();
                images.entries.insert(
                    key.clone(),
                    Entry {
                        state: ImageState::Loading,
                        original: Some(Original {
                            bytes: bytes.clone(),
                            mime: mime.into(),
                        }),
                        bytes: 0,
                        last_used: 0,
                        fit: None,
                    },
                );
                let state = ImageState::Ready {
                    texture: thumb.into_new_texture(cx),
                    width: 64,
                    height: 2,
                };
                settle(cx, &mut images, &key, state, 64 * 2 * 4, Some(fit));
                assert_eq!(images.entries[&key].bytes, bytes.len() + 64 * 2 * 4);
            });
            // No core: zoom can only succeed from the captured SVG, not a
            // second request for today's file or an upscaled thumbnail.
            let state = original_image(cx, None, "host", None, &source, "sheet", None);
            assert!(matches!(state, ImageState::Ready { width: 64, .. }));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while IMAGES.with(|cell| cell.borrow().active.contains_key(&key)) {
                assert!(std::time::Instant::now() < deadline, "SVG did not decode");
                handle_event(cx, &Event::Signal, &[]);
                std::thread::yield_now();
            }
            let state = cached_read("host", None, &source);
            assert!(matches!(
                state,
                ImageState::Ready {
                    width: 4096,
                    height: 128,
                    ..
                }
            ));
            IMAGES.with(|cell| {
                let mut images = cell.borrow_mut();
                assert_eq!(images.entries[&key].bytes, 4096 * 128 * 4);
                forget(&mut images, &key);
            });
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn markdown_measures_without_touching_pixels_and_only_hits_visible_textures() {
        use super::super::canvas::{HitTarget, rect_xywh};
        use super::super::markdown::{self, view::font_epoch_tests::with_native_draw};

        with_native_draw(|cx, d, opts| {
            let source = "![a](https://example.org/a.png)\n\n![b](https://example.org/b.png)";
            let first = http_cache_key(opts.host_id, None, "https://example.org/a.png");
            let second = http_cache_key(opts.host_id, None, "https://example.org/b.png");
            IMAGES.with(|cell| {
                let mut images = cell.borrow_mut();
                for key in [&first, &second] {
                    let texture = ImageBuffer::new(&[255; 32], 4, 2)
                        .unwrap()
                        .into_new_texture(cx);
                    settle(
                        cx,
                        &mut images,
                        key,
                        ImageState::Ready {
                            texture,
                            width: 4,
                            height: 2,
                        },
                        32,
                        None,
                    );
                }
            });
            let before = IMAGES.with(|cell| cell.borrow().tick);
            let height =
                d.measure(|d| markdown::draw(cx, d, opts, source, 0.0, 0.0, 200.0, false, false));
            assert_eq!(IMAGES.with(|cell| cell.borrow().tick), before);
            d.kit.viewport = Some(rect_xywh(0.0, 0.0, 200.0, 80.0));
            d.canvas.begin(DVec2::default());
            assert_eq!(
                markdown::draw(cx, d, opts, source, 0.0, 0.0, 200.0, false, false),
                height
            );
            assert!(matches!(
                d.canvas.hit_at(dvec2(10.0, 10.0)),
                Some(HitTarget::Image { .. })
            ));
            assert!(d.canvas.hit_at(dvec2(10.0, height - 10.0)).is_none());
            IMAGES.with(|cell| {
                let mut images = cell.borrow_mut();
                assert!(images.entries[&first].last_used > images.entries[&second].last_used);
                forget(&mut images, &first);
            });
            d.canvas.begin(DVec2::default());
            assert_eq!(
                markdown::draw(cx, d, opts, source, 0.0, 0.0, 200.0, false, false),
                height
            );
            assert!(d.canvas.hit_at(dvec2(10.0, 10.0)).is_none());
            IMAGES.with(|cell| forget(&mut cell.borrow_mut(), &second));
        });
    }

    #[test]
    fn decoded_images_evict_least_recently_used_over_byte_budget() {
        let mib = 1 << 20;
        let mut images = Images::default();
        for (key, last_used, bytes) in [
            ("loading", 0, 0),
            ("old", 1, 60 * mib),
            ("mid", 2, 30 * mib),
            ("new", 3, 30 * mib),
        ] {
            let state = if bytes == 0 {
                ImageState::Loading
            } else {
                ImageState::Failed
            };
            images.entries.insert(
                key.to_owned(),
                Entry {
                    state,
                    original: None,
                    bytes,
                    last_used,
                    fit: None,
                },
            );
            images.bytes += bytes;
        }
        evict(&mut images, "new");
        let mut kept: Vec<&str> = images.entries.keys().map(String::as_str).collect();
        kept.sort_unstable();
        assert_eq!(kept, ["loading", "mid", "new"]);
        assert_eq!(images.bytes, 60 * mib);
    }
}
