//! Source ownership and admission shared by Files and the timeline. A permit
//! follows a read through the queue and result channel, including stale jobs.

use crate::common::host_http::{IMAGE_MAX_BYTES, ImageBody, MAX_BASE64_BYTES};
use base64::Engine;
use sha2::{Digest, Sha256};
use std::ops::Deref;
use std::sync::{Arc, Mutex};

pub(crate) const TOO_LARGE: &str = "Image exceeds the size limit";
const MAX_HEADER: usize = 1024;
pub(crate) const MAX_URI_BYTES: usize = MAX_BASE64_BYTES + MAX_HEADER;

/// Owned once by the parsed model. Hits and worker jobs share the same
/// allocation; texture and waiter keys never retain the encoded image.
#[derive(Clone, Debug)]
pub struct ImageUri(Arc<Uri>);

pub(crate) struct WeakImageUri(std::sync::Weak<Uri>);

impl WeakImageUri {
    pub(crate) fn upgrade(&self) -> Option<ImageUri> {
        self.0.upgrade().map(ImageUri)
    }
}

#[derive(Debug)]
struct Uri {
    text: String,
    identity: Option<Identity>,
}

#[derive(Debug, PartialEq)]
enum Identity {
    Inline(String),
    Read(String),
}

impl ImageUri {
    /// Eval already has an immutable source identity. Do not hash its
    /// legacy payload on the paint thread to recover a content key.
    pub(crate) fn eval(text: String, identity: u64) -> Self {
        let identity = Self::is_data(&text).then(|| Identity::Inline(format!("eval:{identity}")));
        Self(Arc::new(Uri { text, identity }))
    }

    /// A host filename is literal, not an escaped Markdown URL. The call
    /// identity travels with the hit even when the row is in an overview.
    pub(crate) fn read(path: &str, call: String) -> Self {
        Self(Arc::new(Uri {
            text: path.to_owned(),
            identity: Some(Identity::Read(call)),
        }))
    }

    pub(crate) fn read_id(&self) -> Option<&str> {
        match &self.0.identity {
            Some(Identity::Read(id)) => Some(id),
            _ => None,
        }
    }

    pub(crate) fn downgrade(&self) -> WeakImageUri {
        WeakImageUri(Arc::downgrade(&self.0))
    }

    pub(crate) fn inline_key(&self) -> Option<&str> {
        match &self.0.identity {
            Some(Identity::Inline(key)) => Some(key),
            _ => None,
        }
    }

    pub(crate) fn is_data(text: &str) -> bool {
        text.trim_start()
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    }

    fn decode(&self) -> Result<(Vec<u8>, String), String> {
        let uri = self.trim();
        if uri.len() > MAX_URI_BYTES {
            return Err(TOO_LARGE.into());
        }
        let (header, data) = uri.split_once(',').ok_or("Invalid image URI")?;
        if header.len() >= MAX_HEADER {
            return Err(TOO_LARGE.into());
        }
        let mut fields = header[5..].split(';');
        let mime = fields.next().unwrap_or_default().to_ascii_lowercase();
        let bytes = if fields.any(|field| field.eq_ignore_ascii_case("base64")) {
            let data = data.trim();
            if data.len() > MAX_BASE64_BYTES {
                return Err(TOO_LARGE.into());
            }
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|_| "Invalid base64 image")?
        } else {
            // URI escapes represent bytes, not necessarily UTF-8 (e.g. PNG).
            percent_encoding::percent_decode_str(data)
                .take(IMAGE_MAX_BYTES + 1)
                .collect()
        };
        if bytes.len() > IMAGE_MAX_BYTES {
            return Err(TOO_LARGE.into());
        }
        Ok((bytes, mime))
    }
}

impl From<String> for ImageUri {
    fn from(text: String) -> Self {
        let identity = (Self::is_data(&text) && text.len() <= MAX_URI_BYTES).then(|| {
            Identity::Inline(format!(
                "direct:{}",
                hex::encode(Sha256::digest(text.trim().as_bytes()))
            ))
        });
        Self(Arc::new(Uri { text, identity }))
    }
}

impl From<&str> for ImageUri {
    fn from(text: &str) -> Self {
        Self::from(text.to_owned())
    }
}

impl Deref for ImageUri {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0.text
    }
}

impl PartialEq for ImageUri {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
            || match (self.inline_key(), other.inline_key()) {
                (Some(a), Some(b)) if a.starts_with("direct:") && b.starts_with("direct:") => {
                    a == b
                }
                _ => self.read_id() == other.read_id() && self.0.text == other.0.text,
            }
    }
}

impl PartialEq<&str> for ImageUri {
    fn eq(&self, other: &&str) -> bool {
        &**self == *other
    }
}

pub(crate) enum Input {
    Inline(ImageUri),
    Http(ImageBody),
    Bytes(Arc<Vec<u8>>, String),
}

impl Input {
    /// Consume transport representations before allocating raster pixels.
    pub(crate) fn with_bytes<T>(
        self,
        decode: impl FnOnce(&[u8], &str) -> Result<T, String>,
    ) -> Result<T, String> {
        let (bytes, mime) = match self {
            Self::Inline(uri) => uri.decode()?,
            Self::Http(body) => body.decode()?,
            Self::Bytes(bytes, mime) => return decode(&bytes, &mime),
        };
        decode(&bytes, &mime)
    }
}

/// Bounds retained inputs and output pixels, even when UI polling lags. In
/// addition, only the two worker threads can hold decoder scratch buffers.
const MAX_WORK_BYTES: usize = 256 << 20;
const MAX_JOBS: usize = 64;

#[derive(Clone, Copy)]
pub(crate) enum Consumer {
    Files,
    Timeline,
}

#[derive(Default)]
struct Budget {
    bytes: usize,
    jobs: usize,
    files_waiting: bool,
    timeline_waiting: bool,
    retry_files: bool,
    retry_timeline: bool,
}

impl Budget {
    fn claim(&mut self, bytes: usize, consumer: Consumer) -> bool {
        if self.jobs >= MAX_JOBS || bytes > MAX_WORK_BYTES - self.bytes {
            match consumer {
                Consumer::Files => self.files_waiting = true,
                Consumer::Timeline => self.timeline_waiting = true,
            }
            return false;
        }
        self.bytes += bytes;
        self.jobs += 1;
        true
    }

    fn release(&mut self, bytes: usize) -> (bool, bool) {
        self.bytes -= bytes;
        self.jobs -= 1;
        let files = std::mem::take(&mut self.files_waiting);
        let timeline = std::mem::take(&mut self.timeline_waiting);
        self.retry_files |= files;
        self.retry_timeline |= timeline;
        (files, timeline)
    }
}

// Both image caches live on the same GUI thread. Worker completions must
// credit that thread's budget, even when their owner has already gone away.
thread_local! {
    static BUDGET: Arc<Mutex<Budget>> = Arc::default();
}

pub(crate) struct Work {
    budget: Arc<Mutex<Budget>>,
    bytes: usize,
}

impl Work {
    pub(crate) fn reserve(
        consumer: Consumer,
        input: usize,
        width: u32,
        height: u32,
    ) -> Option<Self> {
        let bytes = input + width as usize * height as usize * 4;
        BUDGET.with(|budget| {
            budget.lock().unwrap().claim(bytes, consumer).then(|| Self {
                budget: budget.clone(),
                bytes,
            })
        })
    }

    pub(crate) fn retry(consumer: Consumer) -> bool {
        BUDGET.with(|budget| {
            let mut budget = budget.lock().unwrap();
            std::mem::take(match consumer {
                Consumer::Files => &mut budget.retry_files,
                Consumer::Timeline => &mut budget.retry_timeline,
            })
        })
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let (files, timeline) = self.budget.lock().unwrap().release(self.bytes);
        if files {
            crate::common::wake::FILES.raise();
        }
        if timeline {
            crate::common::wake::TIMELINE_IMAGES.raise();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_budget_defers_and_wakes_both_consumers_on_release() {
        let mut budget = Budget::default();
        assert!(budget.claim(MAX_WORK_BYTES - 1, Consumer::Timeline));
        assert!(!budget.claim(2, Consumer::Timeline));
        assert!(!budget.claim(2, Consumer::Files));
        assert!(budget.claim(1, Consumer::Files));
        assert_eq!(budget.release(MAX_WORK_BYTES - 1), (true, true));
        assert_eq!(budget.release(1), (false, false));
        assert!(budget.claim(MAX_WORK_BYTES, Consumer::Files));
    }

    #[test]
    fn oversized_inline_header_is_not_treated_as_a_decode_error() {
        let uri = ImageUri::from(format!(
            "data:image/png;{};base64,!",
            "x".repeat(MAX_HEADER)
        ));
        assert_eq!(uri.decode().unwrap_err(), TOO_LARGE);
    }

    #[test]
    fn image_uri_hits_share_storage_and_content_identity() {
        let uri = ImageUri::from(format!("data:image/png;base64,{}", "A".repeat(128 << 10)));
        let hit = uri.clone();
        assert!(Arc::ptr_eq(&uri.0, &hit.0));
        assert!(uri.inline_key().unwrap().len() < 100);
        assert_eq!(uri.inline_key(), ImageUri::from(&*uri).inline_key());
        assert_ne!(
            uri.inline_key(),
            ImageUri::from("data:image/png;base64,AA==").inline_key()
        );
        assert_eq!(
            ImageUri::from("data:image/png,%89PNG").decode().unwrap().0,
            b"\x89PNG"
        );
    }
}
