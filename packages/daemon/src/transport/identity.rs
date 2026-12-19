use super::storage;
use anyhow::{Result, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::path::Path;

pub(crate) async fn stored_server_id(home: &Path) -> Result<Option<String>> {
    let Some(bytes) = storage::read_private(&home.join("server-id")).await? else {
        return Ok(None);
    };
    let id = std::str::from_utf8(&bytes)?.trim();
    if id.is_empty() {
        bail!("Persisted server identity is empty");
    }
    Ok(Some(id.to_owned()))
}

pub(crate) async fn ensure_server_id(home: &Path, override_id: Option<&str>) -> Result<String> {
    let override_id = override_id.map(str::trim).filter(|s| !s.is_empty());
    if let Some(stored) = stored_server_id(home).await? {
        return Ok(override_id.map_or(stored, str::to_owned));
    }
    let id = if let Some(id) = override_id {
        id.to_owned()
    } else {
        let mut bytes = [0u8; 9];
        getrandom::fill(&mut bytes).expect("OS randomness unavailable");
        format!("srv_{}", URL_SAFE_NO_PAD.encode(bytes))
    };
    storage::write_private(&home.join("server-id"), format!("{id}\n").as_bytes()).await?;
    Ok(id)
}

pub async fn hash_daemon_password(password: &str) -> Result<String> {
    let password = password.to_owned();
    tokio::task::spawn_blocking(move || bcrypt::hash(password, 12))
        .await?
        .map_err(Into::into)
}
