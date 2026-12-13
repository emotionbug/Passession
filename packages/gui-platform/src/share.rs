//! Native senders write numbered items. Provider names are labels only, never paths.

use crate::{ImageShareError, PickedFile, SharedImages};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

const MIB: u64 = 1024 * 1024;
const TEXT_LIMIT: usize = 64 * 1024;

fn safe_label(name: &str) -> bool {
    !matches!(name.trim(), "" | "." | "..")
        && name.len() <= 255
        && !name.chars().any(|c| {
            c.is_control()
                || matches!(c, '/' | '\\' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

pub(crate) fn parse(
    directory: PathBuf,
    payload: &Value,
) -> Result<Arc<SharedImages>, ImageShareError> {
    use ImageShareError::*;
    // Own the directory before validating metadata: rejection also releases the batch.
    let mut share = SharedImages {
        directory,
        text: String::new(),
        files: Vec::new(),
        documents: Vec::new(),
    };
    let text = payload["text"].as_str().ok_or(Invalid)?;
    let files = payload["files"].as_array().ok_or(Invalid)?;
    if files.len() > 8 || text.len() > TEXT_LIMIT {
        return Err(Limits);
    }
    if text.contains('\0') || (files.is_empty() && text.trim().is_empty()) {
        return Err(Invalid);
    }
    share.text.push_str(text);
    let mut remaining = 24 * MIB;
    for (index, file) in files.iter().enumerate() {
        let size = file["size"].as_u64().ok_or(Invalid)?;
        if size == 0 {
            return Err(Unsupported);
        }
        if size > remaining.min(12 * MIB) {
            return Err(Limits);
        }
        remaining -= size;
        let mime = file["mimeType"].as_str().ok_or(Invalid)?;
        if mime.len() > 127 || !mime.contains('/') || !mime.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Invalid);
        }
        let name = file["name"].as_str().ok_or(Invalid)?;
        let item = format!("item-{}", index + 1);
        let picked = PickedFile {
            path: share.directory.join(&item),
            name: if safe_label(name) {
                name.to_owned()
            } else {
                item
            },
            mime_type: Some(mime.to_owned()),
            size,
            temporary: true,
        };
        if mime.starts_with("image/") {
            share.files.push(picked);
        } else {
            share.documents.push(picked);
        }
    }
    Ok(Arc::new(share))
}

/// The extension atomically publishes one directory; a claimed manifest must
/// never open a second sheet, including after a process restart.
#[cfg(any(target_os = "ios", test))]
pub(crate) fn claim_ios(
    directory: PathBuf,
    first_launch: bool,
) -> Option<Result<Arc<SharedImages>, ImageShareError>> {
    use ImageShareError::{Invalid, Unreadable};
    use std::{fs, io::ErrorKind};
    let ready = directory.join("manifest.json");
    let claimed = directory.join("claimed");
    match fs::symlink_metadata(&directory) {
        Ok(dir) if dir.is_dir() => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return None,
        _ => return Some(Err(Unreadable)),
    }
    match fs::rename(ready, &claimed) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            // The producer only publishes complete directories. On cold
            // startup this was already consumed, or the OS purged its cache.
            if first_launch {
                let _ = fs::remove_dir_all(&directory);
            }
            return None;
        }
        Err(_) => return Some(Err(Unreadable)),
        Ok(()) => {}
    }
    let read = || {
        let info = fs::symlink_metadata(&claimed).map_err(|_| Unreadable)?;
        // JSON escaping can take six bytes per input byte.
        if !info.is_file() || info.len() > 512 * 1024 {
            return Err(Invalid);
        }
        let bytes = fs::read(&claimed).map_err(|_| Unreadable)?;
        serde_json::from_slice::<Value>(&bytes).map_err(|_| Invalid)
    };
    let payload = match read() {
        Ok(payload) => payload,
        Err(error) => {
            let _ = fs::remove_dir_all(directory);
            return Some(Err(error));
        }
    };
    Some(parse(directory, &payload).and_then(|share| {
        for file in share.files().iter().chain(share.documents()) {
            let info = fs::symlink_metadata(&file.path).map_err(|_| Unreadable)?;
            if !info.is_file() || info.len() != file.size {
                return Err(Unreadable);
            }
        }
        Ok(share)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn inbound_share_separates_attachments_and_never_uses_supplier_paths() {
        let dir = tempfile::tempdir().unwrap();
        let batch = dir.path().join("batch-share");
        fs::create_dir(&batch).unwrap();
        let outside = dir.path().join("other");
        fs::write(&outside, "private").unwrap();
        fs::write(batch.join("item-1"), "photo").unwrap();
        fs::write(batch.join("item-2"), "body").unwrap();
        fs::write(
            batch.join("manifest.json"),
            json!({
                "text":"caption\nhttps://example.org", "files":[
                    {"name":"photo.jpg", "size":5, "mimeType":"image/jpeg"},
                    {"path":"../other", "name":"../other", "size":4, "mimeType":"text/plain"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let share = claim_ios(batch.clone(), true).unwrap().unwrap();
        assert!(claim_ios(batch.clone(), false).is_none());
        assert_eq!(share.text(), "caption\nhttps://example.org");
        assert_eq!(share.files()[0].name, "photo.jpg");
        assert_eq!(share.documents()[0].name, "item-2");
        assert_eq!(fs::read(&share.documents()[0].path).unwrap(), b"body");
        drop(share);
        assert!(!batch.exists());
        assert_eq!(fs::read(outside).unwrap(), b"private");
    }

    #[test]
    fn inbound_share_accepts_links_as_text_and_cleans_invalid_or_abandoned_batches() {
        let dir = tempfile::tempdir().unwrap();
        let batch = dir.path().join("batch-share");
        let text = "paseo://not-a-route";
        let share = parse(batch.clone(), &json!({"text":text,"files":[]})).unwrap();
        assert_eq!(share.text(), text);
        drop(share);
        for data in [
            json!({"text":"한".repeat(TEXT_LIMIT / 3 + 1),"files":[]}),
            json!({"text":"", "files":[{"name":"stale","size":5,"mimeType":"text/plain"}]}),
            json!({"text":"", "files":vec![json!({"name":"f","size":12*MIB,"mimeType":"text/plain"});3]}),
        ] {
            fs::create_dir(&batch).unwrap();
            fs::write(batch.join("manifest.json"), data.to_string()).unwrap();
            assert!(claim_ios(batch.clone(), false).unwrap().is_err());
            assert!(!batch.exists());
        }
        fs::create_dir(&batch).unwrap();
        fs::write(batch.join("claimed"), "already opened").unwrap();
        assert!(claim_ios(batch.clone(), true).is_none());
        assert!(!batch.exists());
    }
}
