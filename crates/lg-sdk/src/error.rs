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
}
