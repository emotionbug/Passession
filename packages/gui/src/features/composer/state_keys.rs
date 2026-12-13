//! Where the composer's persisted data lives (core-api.md "State" / "save_state keys").

use super::drafts::DRAFTS_STORAGE_KEY;
use serde_json::Value;
use std::path::PathBuf;

/// The SharedPreferences draft payload as the core publishes it (`state.prefs[key]`,
/// a JSON string in the Flutter convention). Loading an empty payload authorizes
/// collection of unreferenced image blobs, so wait for an actual preferences load.
pub fn drafts_payload(state: &psess_gui_core::CoreState) -> Option<&Value> {
    if state.get("initialized") != Some(&Value::Bool(true)) {
        return None;
    }
    match state.prefs.get(DRAFTS_STORAGE_KEY) {
        Some(payload) => Some(payload),
        None if !state["storage"]["error"].is_null() => None,
        None => Some(&Value::Null),
    }
}

/// `save_state` key that writes the draft payload.
pub fn drafts_save_key() -> String {
    format!("prefs:{DRAFTS_STORAGE_KEY}")
}

/// Whether the core can persist at all (`storage.writable`).
pub fn storage_error(state: &Value) -> Option<String> {
    let storage = state.get("storage")?;
    match storage.get("error") {
        Some(Value::String(error)) => Some(error.clone()),
        Some(Value::Object(error)) => error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned),
        _ => None,
    }
}

/// Retained composer image blobs: immutable, content-addressed files in the application
/// support directory (never the daemon home).
#[cfg(not(target_arch = "wasm32"))]
pub fn blob_dir() -> PathBuf {
    psess_gui_platform::paths::app_paths()
        .support_dir
        .join(psess_client::migration::NATIVE_DIR)
        .join("composer-blobs")
}

/// Browser draft image blobs are kept in memory for the page session; no directory
/// is used. The shared send and export paths pass this empty location to the store.
#[cfg(target_arch = "wasm32")]
pub fn blob_dir() -> PathBuf {
    PathBuf::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use psess_gui_core::CoreState;
    use serde_json::json;

    #[test]
    fn no_empty_draft_collection_before_preferences_load() {
        assert_eq!(drafts_payload(&CoreState::default()), None);
        let mut state = CoreState::new(json!({"initialized": false}));
        assert_eq!(drafts_payload(&state), None);
        *state.value_mut() = json!({"initialized":true,"storage":{"error":"unreadable"}});
        assert_eq!(drafts_payload(&state), None);
        *state.value_mut() = json!({"initialized":true,"storage":{"error":null}});
        assert_eq!(drafts_payload(&state), Some(&Value::Null));
    }
}
