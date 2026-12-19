//! Native Eval snapshots carry previews in details.images. The final result
//! carries ordered content blocks, with binary data externalized in the journal.
use super::events::array;
use crate::{files, providers::prompt};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
};
use url::Url;

// Matches the client's maximum file-image download.
const MAX_BYTES: usize = 32 << 20;

#[derive(Clone)]
pub(super) struct Images {
    pub blobs: PathBuf,
    pub cache: PathBuf,
}

fn blob(dir: &Path, hash: &str) -> Option<Vec<u8>> {
    if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let path = dir.join(hash);
    if !dir.symlink_metadata().ok()?.is_dir() || !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let file = files::open_no_follow(&path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_BYTES).then_some(bytes)
}

fn inline(data: &str) -> Option<Vec<u8>> {
    let (data, _) = prompt::image_data(data, None);
    if data.len() > MAX_BYTES.div_ceil(3) * 4 {
        return None;
    }
    let engine = if data.ends_with('=') {
        STANDARD
    } else {
        STANDARD_NO_PAD
    };
    engine
        .decode(data)
        .ok()
        .filter(|bytes| bytes.len() <= MAX_BYTES)
}

fn project(part: &Value, images: Option<&Images>) -> Option<Value> {
    let data = part["data"].as_str()?;
    let expected = data.strip_prefix("blob:sha256:");
    let bytes = match expected {
        Some(hash) => blob(&images?.blobs, hash)?,
        None => inline(data)?,
    };
    let mime = files::sniff_image(&bytes)?;
    match mime {
        "image/png" if bytes.get(12..16) == Some(b"IHDR") && bytes.len() >= 33 => {}
        "image/gif" if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") => {}
        "image/jpeg" | "image/webp" => {}
        _ => return None,
    }
    let (width, height) = files::image_dimensions(&bytes, mime)?;
    if width == 0 || height == 0 {
        return None;
    }
    let hash = hex::encode(Sha256::digest(&bytes));
    if expected.is_some_and(|expected| expected != hash) {
        return None;
    }
    let path = prompt::cached_image(&bytes, mime, &hash, images.map(|i| i.cache.as_path())).ok()?;
    let url = Url::from_file_path(path).ok()?;
    Some(json!({"type":"image","url":url,"mimeType":mime}))
}

pub(super) fn image(part: &Value, images: Option<&Images>) -> Value {
    project(part, images).unwrap_or_else(|| json!({"type":"image"}))
}

pub(super) fn output(result: &Value, images: Option<&Images>, changes_projected: bool) -> Value {
    let Some(fields) = result.as_object() else {
        return result.clone();
    };
    let mut output = json!({});
    // The journal embeds content and details directly in the message envelope.
    let journal = result["role"] == "toolResult";
    for (key, value) in fields {
        match key.as_str() {
            "content" => (),
            "details" if value.is_object() => {
                output[key] = Value::Object(
                    value
                        .as_object()
                        .unwrap()
                        .iter()
                        .filter(|(key, _)| {
                            key.as_str() != "images"
                                && !(changes_projected
                                    && matches!(key.as_str(), "changes" | "changesOmitted"))
                        })
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                );
            }
            "details" => output[key] = value.clone(),
            _ if !journal => output[key] = value.clone(),
            _ => (),
        }
    }
    let previews = array(&result["details"]["images"]);
    let content = &result["content"];
    if !content.is_array() && previews.is_empty() {
        if fields.contains_key("content") {
            output["content"] = content.clone();
        }
        return output;
    }
    let mut parts = Vec::with_capacity(array(content).len());
    if let Some(text) = content.as_str() {
        parts.push(json!({"type":"text","text":text}));
    }
    let mut has_images = false;
    for part in array(content) {
        if part["type"] == "image" {
            has_images = true;
            parts.push(image(part, images));
        } else {
            parts.push(part.clone());
        }
    }
    if !has_images {
        parts.extend(previews.iter().map(|part| image(part, images)));
    }
    output["content"] = Value::Array(parts);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omp_eval_images_reject_untrusted_sources_and_bad_payloads() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let images = Images {
            blobs: temp.path().join("blobs"),
            cache: temp.path().join("preview"),
        };
        std::fs::create_dir(&images.blobs)?;
        let gif = STANDARD.decode("R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==")?;
        let valid_hash = hex::encode(Sha256::digest(&gif));
        std::fs::write(temp.path().join(&valid_hash), &gif)?;
        let mut other = gif.clone();
        other[13] = 1;
        let uppercase = hex::encode_upper(Sha256::digest(&other));
        std::fs::write(images.blobs.join(&uppercase), &other)?;
        std::fs::write(images.blobs.join("a".repeat(64)), &gif)?;
        let invalid_hash = hex::encode(Sha256::digest(b"not an image"));
        std::fs::write(images.blobs.join(&invalid_hash), b"not an image")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            temp.path().join(&valid_hash),
            images.blobs.join(&valid_hash),
        )?;
        let mut content = vec![
            json!({"type":"image","url":"https://example.org/image.png"}),
            json!({"type":"image","url":"file:///outside.png"}),
        ];
        for data in [
            format!("blob:sha256:../{valid_hash}"),
            format!("blob:sha256:{uppercase}"),
            format!("blob:sha256:{}", "a".repeat(64)),
            format!("blob:sha256:{invalid_hash}"),
            format!("{}!", STANDARD.encode(gif)),
            STANDARD.encode("not an image"),
        ] {
            content.push(json!({"type":"image","data":data,"mimeType":"image/png"}));
        }
        #[cfg(unix)]
        content.push(json!({"type":"image","data":format!("blob:sha256:{valid_hash}")}));
        let projected = output(&json!({"content":content}), Some(&images), false);
        assert_eq!(
            projected["content"],
            Value::Array(vec![json!({"type":"image"}); content.len()])
        );
        assert!(!images.cache.exists());

        std::fs::create_dir(&images.cache)?;
        let stale = images.cache.join(format!("{valid_hash}.gif"));
        std::fs::write(&stale, &other)?;
        let result = json!({"content":[{"type":"image","data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="}]});
        assert_eq!(
            output(&result, Some(&images), false)["content"][0],
            json!({"type":"image"})
        );
        assert_eq!(std::fs::read(stale)?, other);
        Ok(())
    }
}
