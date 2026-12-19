//! Transport-independent PSESS contracts. JSON Schema assets are the native wire
//! authority; extension fields are preserved rather than discarded by DTO casts.
//! Crypto is socket-independent and never performs application authentication.
pub mod agent_team;
pub mod binary_frames;
pub mod components;
pub mod crypto;
pub mod helpers;
pub mod plugin_ui;
pub mod providers;
pub mod routing;
mod terminal_state;
pub mod timeline;
#[cfg(feature = "schema-validation")]
pub mod wire;
pub mod workflows;

/// Direct daemon WebSocket message limit; encrypted records have their own limit.
pub const MAX_WEBSOCKET_MESSAGE_BYTES: usize = 100 * 1024 * 1024;
/// Per file, across all binary frames. This is not a per-message allowance.
pub const FILE_UPLOAD_MAX_BYTES: u64 = 1024 * 1024 * 1024;
pub const FILE_UPLOAD_CHUNK_BYTES: usize = 128 * 1024;
/// Peer file writers acknowledge admission and each window of binary data.
pub const PEER_FILE_WINDOW_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    #[error("invalid JSON message")]
    Json,
    #[error("message exceeds wire limit")]
    WireLimit,
    #[error("invalid protocol field: {0}")]
    Invalid(&'static str),
    #[error("unknown message type")]
    UnknownMessage,
    #[error("message does not match the wire schema at {0}")]
    Schema(String),
    #[error("invalid connection endpoint")]
    Endpoint,
}
