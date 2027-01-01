use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectMeta {
    pub name: String,
    pub object_id: String,
    pub version: u64,
    pub size: u64,
    pub content_hash: String,
    #[serde(default)]
    pub mime_type: String,
    pub lsn: u64,
    #[serde(default)]
    pub deduplicated: bool,
    /// When this version was committed, in Unix milliseconds; 0 if the server
    /// did not say.
    #[serde(default)]
    pub created_at_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedObject {
    pub name: String,
    pub size: u64,
    pub version: u64,
    pub content_hash: String,
    #[serde(default)]
    pub created_at_unix_ms: u64,
    /// When a photo was taken, by the camera's own clock and without a time
    /// zone: `YYYY-MM-DDTHH:MM:SS`.
    #[serde(default)]
    pub captured_at: Option<String>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub mime_type: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryQuery {
    pub prefix: Option<String>,
    pub after: Option<String>,
    pub limit: Option<usize>,
    pub kind: Option<String>,
    pub mime: Option<String>,
    pub search: Option<String>,
    pub from_unix_ms: Option<u64>,
    pub to_unix_ms: Option<u64>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListResponse {
    pub names: Vec<String>,
    #[serde(default)]
    pub objects: Vec<ListedObject>,
    pub next_after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashObject {
    pub name: String,
    pub size: u64,
    pub version: u64,
    pub content_hash: String,
    #[serde(default)]
    pub created_at_unix_ms: u64,
    #[serde(default)]
    pub deleted_at_unix_ms: Option<u64>,
    #[serde(default)]
    pub expires_at_unix_ms: Option<u64>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub mime_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashResponse {
    #[serde(default)]
    pub objects: Vec<TrashObject>,
    pub next_after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub node_id: String,
    pub uptime_seconds: u64,
    pub next_lsn: u64,
    pub uploads_in_flight: usize,
    pub durability: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub session_id: String,
    pub name: String,
    pub bytes: u64,
    pub chunk_count: usize,
    /// The chunks that have arrived. Empty from a daemon older than v0.12.
    #[serde(default)]
    pub chunks: Vec<SessionChunk>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

/// A chunk that has arrived in an upload session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChunk {
    pub seq: u32,
    /// The hash staging it returned.
    pub hash: String,
    /// Bytes sent.
    pub len: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageChunkMeta {
    pub session_id: String,
    pub seq: u32,
    pub hash: String,
    pub len: u32,
}
