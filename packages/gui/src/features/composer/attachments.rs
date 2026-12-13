//! Ports of `composer/attachment_files.dart`, `forge_attachments.dart` and the descriptive
//! helpers of `attachment_pill.dart`.

use super::json::*;
use psess_gui_platform::ClipboardImage;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use psess_gui_platform::PickedFile as SelectedFile;
#[cfg(target_arch = "wasm32")]
pub(crate) use psess_gui_platform::PickedFileBytes as SelectedFile;
use psess_gui_platform::image::sniff_image_mime_with_hint;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) type ImageBytes = Vec<u8>;
#[cfg(target_arch = "wasm32")]
pub(crate) type ImageBytes = std::sync::Arc<Vec<u8>>;
use serde_json::{Map, Value, json};

/// Inline images travel as base64 in one message, not in the file transfer stream.
pub(crate) const INLINE_IMAGE_MAX_BYTES: u64 = 50 * 1024 * 1024;

fn uses_local_paths(ui: &crate::common::UiContext, host_id: &str) -> bool {
    use crate::features::workspace::host;
    !cfg!(target_arch = "wasm32")
        && !host::is_mobile()
        && host::host(&ui.state, host_id).is_some_and(|host| host.is_local())
}

pub(crate) fn file_action(ui: &crate::common::UiContext, host_id: &str) -> String {
    super::i18n::t(if uses_local_paths(ui, host_id) {
        "composer.attachments.insertFilePath"
    } else {
        "composer.attachments.addFile"
    })
}

/// Match the terminal's host identity check, but insert plain text, not shell quoting.
/// Do not open, canonicalize or size-check a local reference. Preserve symlinks.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn local_paths<'a>(
    ui: &mut crate::common::UiContext,
    host_id: &str,
    paths: impl Iterator<Item = &'a std::path::Path>,
) -> Option<String> {
    if !uses_local_paths(ui, host_id) {
        return None;
    }
    let mut text = String::new();
    for path in paths {
        let absolute;
        let path = if path.is_absolute() {
            path
        } else {
            match std::path::absolute(path) {
                Ok(value) => {
                    absolute = value;
                    &absolute
                }
                Err(error) => {
                    ui.toast(error.to_string(), true);
                    continue;
                }
            }
        };
        let Some(path) = path.to_str() else {
            ui.toast(super::i18n::t("composer.errors.invalidFilePath"), true);
            continue;
        };
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(path);
    }
    Some(text)
}

pub(crate) fn file_too_large(name: &str) -> String {
    super::i18n::t_args(
        "composer.errors.fileTooLarge",
        &[("size", "1GiB"), ("fileName", name)],
    )
}

/// attachments/file-types.ts RASTER_IMAGE_MIME_TYPE_BY_EXTENSION.
const RASTER_IMAGE_MIME_TYPES: &[(&str, &str)] = &[
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
    (".bmp", "image/bmp"),
    (".heic", "image/heic"),
    (".heif", "image/heif"),
    (".avif", "image/avif"),
    (".tif", "image/tiff"),
    (".tiff", "image/tiff"),
];

/// The extensions an image picker accepts (RASTER_IMAGE_FILE_EXTENSIONS).
pub fn raster_image_extensions() -> Vec<String> {
    RASTER_IMAGE_MIME_TYPES
        .iter()
        .map(|(ext, _)| ext[1..].to_owned())
        .collect()
}

/// file-types.ts getFileExtension: lower-cased extension with its dot, without query/fragment.
pub fn file_extension(path: &str) -> String {
    let normalized = path.split('#').next().unwrap_or("");
    let normalized = normalized.split('?').next().unwrap_or("");
    match normalized.rfind('.') {
        Some(index) => normalized[index..].to_lowercase(),
        None => String::new(),
    }
}

/// file-types.ts getRasterImageMimeTypeFromPath.
pub fn raster_image_mime_type(path: &str) -> Option<&'static str> {
    let extension = file_extension(path);
    RASTER_IMAGE_MIME_TYPES
        .iter()
        .find(|(ext, _)| *ext == extension)
        .map(|(_, mime)| *mime)
}

/// file-types.ts getMimeTypeFromPath.
pub fn mime_type_for_path(path: &str) -> &'static str {
    raster_image_mime_type(path).unwrap_or("application/octet-stream")
}

/// Hosts without forge search take the legacy GitHub attachment kinds.
pub fn uses_legacy_forge(server_info: &Value) -> bool {
    get(get(server_info, "features"), "forgeSearch") != &Value::Bool(true)
}

/// The wire attachment for a forge search item.
pub fn forge_attachment(item: &Value, legacy: bool) -> Value {
    let kind = s(get(item, "kind"));
    let change = kind == "change_request" || kind == "pr";
    let mut out = Map::new();
    let kind_name = match (legacy, change) {
        (true, true) => "github_pr",
        (true, false) => "github_issue",
        (false, true) => "forge_change_request",
        (false, false) => "forge_issue",
    };
    let mime = match (legacy, change) {
        (true, true) => "application/github-pr",
        (true, false) => "application/github-issue",
        (false, true) => "application/paseo-forge-change-request",
        (false, false) => "application/paseo-forge-issue",
    };
    out.insert("type".into(), json!(kind_name));
    out.insert("mimeType".into(), json!(mime));
    if !legacy {
        let forge = item
            .get("forge")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(json!("github"));
        out.insert("forge".into(), forge);
    }
    for key in ["number", "title", "url"] {
        out.insert(key.into(), get(item, key).clone());
    }
    let mut extra = vec!["body"];
    if !legacy {
        extra.push("projectPath");
    }
    if change {
        extra.extend(["baseRefName", "headRefName"]);
    }
    for key in extra {
        if let Some(value) = item.get(key).filter(|v| !v.is_null()) {
            out.insert(key.into(), value.clone());
        }
    }
    Value::Object(out)
}

/// forge_picker.dart forgeItemKey: `change_request:N` / `issue:N` of an item or attachment.
pub fn forge_item_key(item: &Value) -> String {
    let kind = item
        .get("kind")
        .filter(|v| !v.is_null())
        .unwrap_or(get(item, "type"));
    let change = matches!(
        s(kind),
        "change_request" | "pr" | "github_pr" | "forge_change_request"
    );
    format!(
        "{}:{}",
        if change { "change_request" } else { "issue" },
        display(get(item, "number"))
    )
}

/// git/forge.ts getForgePresentation: GitLab says "MR" with "!", others "PR" with "#".
pub fn forge_change_request(forge: &Value) -> (&'static str, &'static str) {
    if forge.as_str() == Some("gitlab") {
        ("MR", "!")
    } else {
        ("PR", "#")
    }
}

/// Accessibility kind and number of a forge attachment, None for other attachments.
pub fn forge_labels(attachment: &Value) -> Option<(String, String)> {
    let kind = attachment
        .get("kind")
        .filter(|v| !v.is_null())
        .unwrap_or(get(attachment, "type"));
    let kind = s(kind);
    let change = kind == "github_pr" || kind == "forge_change_request";
    if !change && kind != "github_issue" && kind != "forge_issue" {
        return None;
    }
    let (abbrev, prefix) = forge_change_request(get(attachment, "forge"));
    let number = display(get(attachment, "number"));
    Some(if change {
        (abbrev.to_owned(), format!("{prefix}{number}"))
    } else {
        ("issue".to_owned(), format!("#{number}"))
    })
}

/// Which glyph an attachment pill shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentGlyph {
    FileText,
    CircleDot,
    GitPullRequest,
}

/// attachment_pill.dart describe: title, type subtitle (None: localized "File"), glyph.
pub fn describe(attachment: &Value) -> (String, Option<String>, AttachmentGlyph) {
    let path = s(get(attachment, "path"));
    let kind = attachment
        .get("kind")
        .filter(|v| !v.is_null())
        .unwrap_or(get(attachment, "type"));
    match s(kind) {
        "workspace_file" => {
            let selection = get(attachment, "selection");
            let subtitle = if s(get(selection, "kind")) == "line_range" {
                format!(
                    "{path} · {}-{}",
                    display(get(selection, "startLine")),
                    display(get(selection, "endLine"))
                )
            } else {
                path.to_owned()
            };
            (
                remote_basename(path),
                Some(subtitle),
                AttachmentGlyph::FileText,
            )
        }
        "github_issue" | "forge_issue" => {
            let number = display(get(attachment, "number"));
            (
                s_or(get(attachment, "title"), &format!("#{number}")).to_owned(),
                Some(format!("Issue #{number}")),
                AttachmentGlyph::CircleDot,
            )
        }
        "github_pr" | "forge_change_request" => {
            let (abbrev, prefix) = forge_change_request(get(attachment, "forge"));
            let number = display(get(attachment, "number"));
            (
                s_or(get(attachment, "title"), &format!("{prefix}{number}")).to_owned(),
                Some(format!("{abbrev} {prefix}{number}")),
                AttachmentGlyph::GitPullRequest,
            )
        }
        _ => {
            let fallback = if path.is_empty() {
                "Attachment".to_owned()
            } else {
                path.rsplit('/').next().unwrap_or(path).to_owned()
            };
            let name = s_or(
                get(attachment, "fileName"),
                s_or(get(attachment, "title"), &fallback),
            )
            .to_owned();
            let label = file_type_label(&name);
            (name, label, AttachmentGlyph::FileText)
        }
    }
}

/// attachments/file-types.ts getFileTypeLabel: the upper-cased extension.
pub fn file_type_label(path: &str) -> Option<String> {
    let normalized = path.split('#').next().unwrap_or("");
    let normalized = normalized.split('?').next().unwrap_or("");
    let dot = normalized.rfind('.')?;
    if dot == normalized.len() - 1 {
        return None;
    }
    Some(normalized[dot + 1..].to_uppercase())
}

/// files/remote_path.dart remoteBasename: last path segment of a POSIX or Windows path.
pub fn remote_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return path.to_owned();
    }
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_owned()
}

/// chat_drafts.dart wireAttachment: workspace files are sent as text references.
pub fn wire_attachment(attachment: &Value) -> Value {
    if s(get(attachment, "kind")) != "workspace_file" {
        return attachment.clone();
    }
    let path = s(get(attachment, "path"));
    let selection = get(attachment, "selection");
    let lines = if s(get(selection, "kind")) == "line_range" {
        format!(
            "\nLines: {}-{}",
            display(get(selection, "startLine")),
            display(get(selection, "endLine"))
        )
    } else {
        String::new()
    };
    json!({
        "type": "text",
        "mimeType": "text/plain",
        "title": remote_basename(path),
        "text": format!("Workspace file: {path}{lines}"),
    })
}

#[derive(Clone, Debug)]
pub enum ImageImportError {
    InvalidFile(String),
    InvalidClipboard,
    Io(String),
}

impl ImageImportError {
    pub(crate) fn message(self) -> String {
        match self {
            Self::InvalidFile(name) => invalid_image_file_message(&name),
            Self::InvalidClipboard => super::i18n::t("composer.errors.pasteImageFailed"),
            Self::Io(message) => message,
        }
    }
}

pub(crate) fn invalid_image_file_message(name: &str) -> String {
    format!("{name}: {}", super::i18n::t("composer.errors.uploadFailed"))
}

pub(crate) fn read_image_file(
    file: &SelectedFile,
) -> Result<(ImageBytes, &'static str), ImageImportError> {
    #[cfg(not(target_arch = "wasm32"))]
    let bytes = std::fs::read(&file.path)
        .map_err(|error| ImageImportError::Io(format!("{}: {error}", file.name)))?;
    #[cfg(target_arch = "wasm32")]
    let bytes = file.bytes.clone();
    let mime = sniff_image_mime_with_hint(&bytes, file.mime_type.as_deref())
        .ok_or_else(|| ImageImportError::InvalidFile(file.name.clone()))?;
    Ok((bytes, mime))
}

pub(crate) fn clipboard_image_mime(
    image: &ClipboardImage,
) -> Result<&'static str, ImageImportError> {
    sniff_image_mime_with_hint(&image.bytes, Some(&image.mime_type))
        .ok_or(ImageImportError::InvalidClipboard)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn clipboard_image_import_uses_bytes_instead_of_the_declared_mime() {
        let png = psess_gui_platform::image::encode_rgba_png(1, 1, &[0, 0, 0, 255]).unwrap();
        let mut clipboard = ClipboardImage {
            bytes: Arc::new(png),
            mime_type: "text/plain".into(),
        };
        assert_eq!(clipboard_image_mime(&clipboard).unwrap(), "image/png");

        clipboard.bytes = Arc::new(b"not an image".to_vec());
        clipboard.mime_type = "image/png".into();
        assert!(matches!(
            clipboard_image_mime(&clipboard),
            Err(ImageImportError::InvalidClipboard)
        ));
    }
}
