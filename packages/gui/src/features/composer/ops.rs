//! Async bodies run through `CoreHandle::operation` on the core runtime (never the GUI
//! thread). They read retained image blobs / picked files, encode them for the wire and call
//! the SDK. Results always come back as an envelope so the daemon's error payload (message
//! receipts, upload errors) survives: `{"ok": true, "payload": …}` or
//! `{"ok": false, "error": {"code", "message", "details", "outcomeUnknown"}}`.

use super::blobs::read_blob;
use base64::Engine;
use psess_client::{ClientError, DaemonClient, RequestOptions};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

use super::attachments::{SelectedFile, file_too_large, mime_type_for_path};
use crate::common::UiContext;

enum UploadSource {
    #[cfg(not(target_arch = "wasm32"))]
    Path(PathBuf),
    #[cfg(target_arch = "wasm32")]
    Bytes(Arc<Vec<u8>>),
    Paste(Arc<str>),
}

pub(crate) struct UploadFile {
    pub name: String,
    pub mime: String,
    pub size: u64,
    source: UploadSource,
}

impl From<SelectedFile> for UploadFile {
    fn from(file: SelectedFile) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        let (source, size) = (UploadSource::Path(file.path), file.size);
        #[cfg(target_arch = "wasm32")]
        let (source, size) = {
            let size = file.bytes.len() as u64;
            (UploadSource::Bytes(file.bytes), size)
        };
        let mime = file
            .mime_type
            .unwrap_or_else(|| mime_type_for_path(&file.name).to_owned());
        Self {
            name: file.name,
            mime,
            size,
            source,
        }
    }
}

impl UploadFile {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn from_path(path: PathBuf, name: String, mime: String, size: u64) -> Self {
        Self {
            name,
            mime,
            size,
            source: UploadSource::Path(path),
        }
    }

    /// OMP counts `split("\n")` segments, including the empty one after a
    /// trailing newline. Only native paste events can bypass editor insertion.
    pub(crate) fn from_paste(
        event: &makepad_widgets::TextInputEvent,
        threshold: Option<u64>,
    ) -> Option<Self> {
        let lines = usize::try_from(threshold?).ok()?;
        if !event.was_paste
            || event.replace_last
            || lines == 0
            || event.input.split('\n').nth(lines).is_none()
            || event.input.len() as u64 > psess_protocol::FILE_UPLOAD_MAX_BYTES
        {
            return None;
        }
        Some(Self {
            name: "paste.md".into(),
            mime: "text/plain".into(),
            size: event.input.len() as u64,
            source: UploadSource::Paste(Arc::from(event.input.as_str())),
        })
    }

    pub(crate) fn paste_text(&self) -> Option<Arc<str>> {
        match &self.source {
            UploadSource::Paste(text) => Some(text.clone()),
            _ => None,
        }
    }
}

pub(crate) fn keep_uploadable_files(ui: &mut UiContext, files: &mut Vec<UploadFile>) {
    let mut rejected = Vec::new();
    files.retain(|file| {
        if file.size <= psess_protocol::FILE_UPLOAD_MAX_BYTES {
            return true;
        }
        rejected.push(file_too_large(&file.name));
        false
    });
    if !rejected.is_empty() {
        ui.toast(rejected.join("\n"), true);
    }
}

/// SDK codes whose outcome is unknown once the request was submitted.
fn outcome_unknown(error: &ClientError) -> bool {
    if let Some(details) = &error.details {
        if details["error"] == "agent_request_outcome_unknown"
            || details["receipt"]["phase"] == "outcome_unknown"
        {
            return true;
        }
        if let Some(flag) = details["outcomeUnknown"].as_bool() {
            return flag;
        }
    }
    matches!(
        error.code.as_str(),
        "DAEMON_REQUEST_TIMEOUT" | "DAEMON_CONNECTION_LOST" | "DAEMON_REQUEST_CANCELLED"
    ) && !error.message.contains("before submission")
}

pub fn envelope_error(error: anyhow::Error) -> Value {
    match error.downcast::<ClientError>() {
        Ok(error) => {
            let unknown = outcome_unknown(&error);
            json!({
                "ok": false,
                "error": {
                    "code": error.code,
                    "message": error.message,
                    "details": error.details.unwrap_or(Value::Null),
                    "outcomeUnknown": unknown,
                }
            })
        }
        Err(error) => json!({
            "ok": false,
            "error": {"code": "CLIENT_ERROR", "message": error.to_string(), "details": null, "outcomeUnknown": false}
        }),
    }
}

/// A local failure before anything reached the daemon (definite: nothing was sent).
fn local_failure(message: String) -> Value {
    json!({"code": "LOCAL_ERROR", "message": message, "details": null, "outcomeUnknown": false})
}

fn local_error(message: String) -> Value {
    json!({"ok": false, "error": local_failure(message)})
}

/// Wire images: retained blobs are read and base64-encoded; inline legacy images pass as-is.
async fn wire_images(images: Vec<Value>, blob_dir: PathBuf) -> Result<Vec<Value>, String> {
    let encode = move || {
        images
            .into_iter()
            .map(|image| {
                let mime = image.get("mimeType").and_then(Value::as_str).unwrap_or("image/png").to_owned();
                if let Some(id) = image.get("blobId").and_then(Value::as_str) {
                    let bytes = read_blob(&blob_dir, id)?;
                    Ok(json!({"data": base64::engine::general_purpose::STANDARD.encode(bytes.as_slice()), "mimeType": mime}))
                } else {
                    Ok(json!({
                        "data": image.get("data").cloned().unwrap_or(Value::Null),
                        "mimeType": mime,
                    }))
                }
            })
            .collect()
    };
    #[cfg(not(target_arch = "wasm32"))]
    return tokio::task::spawn_blocking(encode)
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(target_arch = "wasm32")]
    encode()
}

/// Run one RPC whose request may carry composer images (send_agent_message, agent.create;
/// workspace.create has none). `images` replace the request's `images` field once encoded.
/// `timeout` None = no deadline (creation lifecycle).
pub async fn rpc_with_images(
    client: Arc<DaemonClient>,
    request: String,
    response: String,
    mut fields: Value,
    images: Option<Vec<Value>>,
    blob_dir: PathBuf,
    timeout: Option<std::time::Duration>,
) -> anyhow::Result<Value> {
    if let Some(images) = images {
        let wire = match wire_images(images, blob_dir).await {
            Ok(wire) => wire,
            Err(message) => return Ok(local_error(message)),
        };
        if let Some(map) = fields.as_object_mut() {
            map.insert("images".into(), Value::Array(wire));
        }
    }
    let options = RequestOptions {
        timeout: timeout.unwrap_or(std::time::Duration::ZERO),
        ..RequestOptions::default()
    };
    match client.rpc(&request, &response, fields, options).await {
        Ok(payload) => {
            if payload.get("ok") == Some(&Value::Bool(false)) {
                let message = payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("The daemon rejected this operation")
                    .to_owned();
                return Ok(
                    json!({"ok": false, "error": {"code": "DAEMON_RPC_ERROR", "message": message, "details": payload, "outcomeUnknown": false}}),
                );
            }
            Ok(json!({"ok": true, "payload": payload}))
        }
        Err(error) => Ok(envelope_error(error)),
    }
}

/// Upload each selected file in order, retaining other acknowledgements on failure.
pub(crate) async fn upload_files(
    client: Arc<DaemonClient>,
    files: Vec<UploadFile>,
) -> anyhow::Result<Value> {
    let single = files.len() == 1;
    let mut uploaded = Vec::with_capacity(files.len());
    let mut errors = Vec::new();
    for UploadFile {
        source, name, mime, ..
    } in files
    {
        match upload_one(&client, source, &name, &mime).await {
            Ok(file) => uploaded.push(file),
            Err(mut error) => {
                let message = error["message"].as_str().unwrap_or_default();
                if !message.trim().is_empty() {
                    error["message"] = Value::String(format!("{name}: {message}"));
                }
                if single {
                    return Ok(json!({"ok": false, "error": error}));
                }
                errors.push(error);
            }
        }
    }
    Ok(json!({"ok": true, "payload": {"files": uploaded, "errors": errors}}))
}

async fn upload_one(
    client: &DaemonClient,
    source: UploadSource,
    name: &str,
    mime: &str,
) -> Result<Value, Value> {
    let options = RequestOptions {
        timeout: std::time::Duration::ZERO,
        ..RequestOptions::default()
    };
    let paste = matches!(&source, UploadSource::Paste(_));
    let result = match source {
        UploadSource::Paste(text) => {
            client
                .upload_file(name, mime, &now_rfc3339(), text.as_bytes(), options)
                .await
        }
        #[cfg(target_arch = "wasm32")]
        UploadSource::Bytes(bytes) => {
            client
                .upload_file(name, mime, &now_rfc3339(), &bytes, options)
                .await
        }
        #[cfg(not(target_arch = "wasm32"))]
        UploadSource::Path(path) => {
            // A selection can wait in the queue. Measure the open file, not the old picker path.
            let io_error = |err: std::io::Error| local_failure(err.to_string());
            let file = tokio::fs::File::open(path).await.map_err(io_error)?;
            let metadata = file.metadata().await.map_err(io_error)?;
            if metadata.len() > psess_protocol::FILE_UPLOAD_MAX_BYTES {
                return Err(json!({"code": "FILE_TOO_LARGE", "message": name}));
            }
            let modified = metadata
                .modified()
                .map(chrono_like_rfc3339)
                .unwrap_or_else(|_| now_rfc3339());
            let reader =
                tokio::io::BufReader::with_capacity(psess_protocol::FILE_UPLOAD_CHUNK_BYTES, file);
            client
                .upload_reader(name, mime, &modified, metadata.len(), reader, options)
                .await
        }
    };
    match result {
        Ok(mut response) => {
            let mut file = response
                .get_mut("file")
                .map(Value::take)
                .unwrap_or_default();
            if response.get("error").is_some_and(|e| !e.is_null()) || file.is_null() {
                let message = response
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("Upload was not acknowledged")
                    .to_owned();
                return Err(local_failure(message));
            }
            if paste {
                file["ompPaste"] = Value::Bool(true);
            }
            Ok(file)
        }
        Err(error) => Err(envelope_error(error)["error"].take()),
    }
}

/// RFC 3339 UTC timestamp without pulling a date crate into the composer.
fn chrono_like_rfc3339(time: std::time::SystemTime) -> String {
    let secs = time
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.000Z")
}

pub fn now_rfc3339() -> String {
    chrono_like_rfc3339(std::time::SystemTime::now())
}

/// Decode an operation envelope: Ok(payload) or Err(error object).
pub fn open_envelope(value: &Value) -> Result<Value, Value> {
    if value.get("ok") == Some(&Value::Bool(true)) {
        Ok(value.get("payload").cloned().unwrap_or(Value::Null))
    } else {
        Err(value
            .get("error")
            .cloned()
            .unwrap_or_else(|| json!({"message": "Operation failed"})))
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn omp_paste_uses_strict_line_cutoff_and_skips_ime_and_empty_clipboards() {
        let mut input = makepad_widgets::TextInputEvent {
            input: "한글\r\n".repeat(1999),
            was_paste: true,
            replace_last: false,
        };
        assert!(UploadFile::from_paste(&input, Some(2000)).is_none());
        input.input.push('\n');
        let file = UploadFile::from_paste(&input, Some(2000)).unwrap();
        assert_eq!(file.paste_text().as_deref(), Some(input.input.as_str()));
        assert_eq!(file.size, input.input.len() as u64);
        assert!(UploadFile::from_paste(&input, Some(0)).is_none());
        assert!(UploadFile::from_paste(&input, None).is_none());
        input.input = "a\nb\nc".to_owned();
        assert!(UploadFile::from_paste(&input, Some(2)).is_some());
        input.was_paste = false;
        assert!(UploadFile::from_paste(&input, Some(2)).is_none());
        input.was_paste = true;
        input.replace_last = true;
        assert!(UploadFile::from_paste(&input, Some(2)).is_none());
        input.replace_last = false;
        input.input.clear();
        assert!(UploadFile::from_paste(&input, Some(1)).is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn markup_sends_only_the_edited_pixels_not_the_local_original() {
        let dir = std::env::temp_dir().join(format!("psess-markup-wire-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let bytes = psess_gui_platform::image::encode_rgba_png(1, 1, &[255, 0, 0, 255]).unwrap();
        let id = "1".repeat(64);
        std::fs::write(dir.join(&id), &bytes).unwrap();
        let image = json!({
            "blobId": id,
            "mimeType": "image/png",
            "fileName": "screen-annotated.png",
            "markupOriginal": {"blobId": "2".repeat(64), "fileName": "private.jpg"}
        });
        let wire = wire_images(vec![image], dir.clone()).await.unwrap();
        assert_eq!(
            wire,
            vec![json!({
                "data": base64::engine::general_purpose::STANDARD.encode(bytes),
                "mimeType": "image/png"
            })]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
