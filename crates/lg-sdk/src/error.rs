use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("http client error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("invalid client configuration: {0}")]
    Configuration(String),

    #[error("server returned error ({status}): {message}")]
    Api {
        status: reqwest::StatusCode,
        kind: String,
        message: String,
    },

    #[error("json parsing error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("object {name} not found")]
    NotFound { name: String },

    #[error("unauthorized: {message}")]
    Unauthorized { message: String },

    #[error("download truncation: expected {expected} bytes from Content-Length, got {actual}")]
    TruncatedDownload { expected: u64, actual: u64 },

    /// The object name cannot be addressed faithfully through the HTTP API, so
    /// the request was not sent.
    #[error("invalid object name {name:?}: {reason}")]
    InvalidName { name: String, reason: &'static str },
}

/// Error kinds after which re-sending the same write with the same idempotency
/// key is safe and expected to succeed.
const RETRYABLE_WRITE_KINDS: &[&str] = &["index_behind", "index_stale", "upload_raced", "busy"];

impl Error {
    /// The daemon's machine-readable error kind, for errors it reported.
    /// Branch on this rather than on the message.
    pub fn kind(&self) -> Option<&str> {
        match self {
            Error::Api { kind, .. } => Some(kind),
            Error::NotFound { .. } => Some("not_found"),
            Error::Unauthorized { .. } => Some("unauthorized"),
            _ => None,
        }
    }

    /// Whether a failed write is nevertheless durable (`index_behind`): the
    /// journal took it, but the node has not made it visible yet. Re-send it
    /// with the same idempotency key to receive its result; never treat it as
    /// lost.
    pub fn is_committed(&self) -> bool {
        self.kind() == Some("index_behind")
    }

    /// Whether re-sending the same write with the same idempotency key is
    /// safe and expected to succeed: the node is catching its index up from
    /// the journal, or a staged chunk moved under the upload.
    pub fn is_retryable_write(&self) -> bool {
        self.kind()
            .is_some_and(|kind| RETRYABLE_WRITE_KINDS.contains(&kind))
    }
}
