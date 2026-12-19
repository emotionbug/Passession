use crate::providers::prompt::{materialize_image, render_attachment};
use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use std::{fs, io, io::Read, path::Path};

pub(super) fn is_paste(block: &Value) -> bool {
    block["type"] == "uploaded_file" && block["ompPaste"] == true
}

/// Paste uploads are still ordinary retained files for draft retries. Never open a
/// client-supplied path, or let an attachment choose a name inside the session.
pub(super) fn save_paste(home: &Path, root: &Path, block: &Value) -> Result<String> {
    let id = block["id"]
        .as_str()
        .filter(|id| crate::files::is_upload_id(id))
        .context("Invalid paste upload ID")?;
    let size = block["size"]
        .as_u64()
        .filter(|size| *size <= psess_protocol::FILE_UPLOAD_MAX_BYTES)
        .context("Invalid paste upload size")?;
    let uploads = home.join("uploads");
    let directory = uploads.join(id);
    let path = directory.join("paste.md");
    ensure!(
        block["fileName"] == "paste.md"
            && block["mimeType"] == "text/plain"
            && block["path"].as_str().map(Path::new) == Some(path.as_path())
            && uploads.symlink_metadata()?.is_dir()
            && directory.symlink_metadata()?.is_dir()
            && path.symlink_metadata()?.is_file(),
        "Invalid paste upload"
    );
    let source = crate::files::open_no_follow(&path)?;
    ensure!(
        source.metadata()?.len() == size,
        "Paste upload size changed"
    );
    fs::create_dir_all(root)?;
    ensure!(
        root.symlink_metadata()?.is_dir(),
        "Invalid OMP local:// root"
    );
    let mut staged = tempfile::NamedTempFile::new_in(root)?;
    ensure!(
        io::copy(&mut source.take(size + 1), &mut staged)? == size,
        "Paste upload changed during transfer"
    );
    // OMP itself and sibling clients also write here. Never replace a file,
    // including when resuming a session with an existing paste counter.
    let mut index = 1;
    loop {
        let name = format!("paste-{index}.md");
        match staged.persist_noclobber(root.join(&name)) {
            Ok(_) => return Ok(format!("local://{name}")),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                staged = error.file;
                index += 1;
            }
            Err(error) => return Err(error.error.into()),
        }
    }
}

pub fn convert(prompt: &Value, model: &Value) -> Result<Value> {
    if let Some(text) = prompt.as_str() {
        return Ok(json!({"message":text}));
    }
    let blocks = prompt
        .as_array()
        .ok_or_else(|| anyhow!("Prompt must be text or content blocks"))?;
    let forward_images = model["input"]
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v == "image"));
    let mut text = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        if block["type"] == "image" {
            if forward_images {
                images.push(
                    json!({"type":"image","data":block["data"],"mimeType":block["mimeType"]}),
                );
            } else {
                let data = block["data"]
                    .as_str()
                    .ok_or_else(|| anyhow!("Image data missing"))?;
                text.push(match materialize_image(data, block["mimeType"].as_str()) {
                    Ok(path) => format!("[Image available at: {}]", path.display()),
                    Err(error) => {
                        format!("[Image attachment omitted: failed to write local file ({error})]")
                    }
                });
            }
        } else {
            text.push(render_attachment(block)?);
        }
    }
    let mut payload = json!({"message":text.join("\n\n")});
    if !images.is_empty() {
        payload["images"] = json!(images);
    }
    Ok(payload)
}
