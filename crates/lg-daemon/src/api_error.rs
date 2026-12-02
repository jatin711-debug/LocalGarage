//! Turning engine failures into honest HTTP.
//!
//! The mapping that matters most is [`lg_core::Error::IndexBehind`]. It means
//! the commit point was passed and the object is durable, but this node cannot
//! serve it until it restarts. Reporting that as a plain failure would tell the
//! client its write was lost when it was not, so the response says exactly what
//! happened and carries the LSN.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use lg_core::Error;
use serde_json::json;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    /// Stable machine-readable slug. Clients should branch on this, not on prose.
    pub kind: &'static str,
    pub message: String,
    pub retry_after_secs: Option<u64>,
}

impl ApiError {
    pub fn new(status: StatusCode, kind: &'static str, message: impl Into<String>) -> Self {
        ApiError {
            status,
            kind,
            message: message.into(),
            retry_after_secs: None,
        }
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        ApiError::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        ApiError::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn payload_too_large(message: impl Into<String>) -> Self {
        ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
    }

    /// The engine lock was poisoned by a panic. In-memory writer state may no
    /// longer match the disk, so the node refuses to serve rather than guess.
    pub fn engine_unusable() -> Self {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "engine_unusable",
            "the storage engine panicked and this process must be restarted",
        )
    }

    /// The node is running as a follower read-replica and rejects mutating writes.
    pub fn read_only_replica(primary: Option<&str>) -> Self {
        let msg = match primary {
            Some(url) => {
                format!("mutations not permitted on follower replica; write to primary at {url}")
            }
            None => "mutations not permitted on follower replica".to_string(),
        };
        ApiError::new(StatusCode::FORBIDDEN, "read_only_replica", msg)
    }

    pub fn rate_limited(retry_after_secs: u64, message: impl Into<String>) -> Self {
        let mut error = ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", message);
        error.retry_after_secs = Some(retry_after_secs);
        error
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(json!({
            "error": self.message,
            "kind": self.kind,
        }));
        let mut response = (self.status, body).into_response();
        if let Some(seconds) = self.retry_after_secs {
            if let Ok(value) = seconds.to_string().parse() {
                response.headers_mut().insert("retry-after", value);
            }
        }
        response
    }
}

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        use StatusCode as S;

        let (status, kind) = match &error {
            // The write landed. Saying otherwise would be a lie about durability.
            Error::IndexBehind { .. } => (S::SERVICE_UNAVAILABLE, "index_behind"),
            Error::IndexStale { .. } | Error::IndexGap { .. } => {
                (S::SERVICE_UNAVAILABLE, "index_stale")
            }
            Error::JournalUnusable { .. } => (S::SERVICE_UNAVAILABLE, "journal_unusable"),
            // Nothing was committed; an immediate retry is expected to work.
            Error::StagedChunkVanished { .. } => (S::SERVICE_UNAVAILABLE, "upload_raced"),
            Error::MaintenanceHeld { .. } => (S::CONFLICT, "maintenance_deferred"),

            // Damage the caller cannot do anything about, but must not be told
            // is merely "not found".
            Error::BlobCorrupt { .. } | Error::ChecksumMismatch { .. } => {
                (S::INTERNAL_SERVER_ERROR, "data_corrupt")
            }
            Error::BlobMissing { .. } => (S::INTERNAL_SERVER_ERROR, "data_missing"),
            Error::ChunkLenMismatch { .. } => (S::INTERNAL_SERVER_ERROR, "manifest_mismatch"),
            Error::IndexCorrupt { .. } => (S::INTERNAL_SERVER_ERROR, "index_corrupt"),
            Error::Journal(_) => (S::INTERNAL_SERVER_ERROR, "journal_damaged"),

            Error::OutOfSpace { .. } => (S::INSUFFICIENT_STORAGE, "out_of_space"),
            Error::HistoryUnavailable { .. } => (S::CONFLICT, "replication_resync_required"),
            Error::LsnGap { .. } => (S::CONFLICT, "replication_lsn_gap"),
            Error::ReplicationDiverged { .. } => (S::CONFLICT, "replication_history_diverged"),
            Error::SessionChunkTooLarge { .. } => (S::PAYLOAD_TOO_LARGE, "too_large"),
            Error::ObjectTooLarge { .. } => (S::PAYLOAD_TOO_LARGE, "too_large"),

            Error::ReservedMetaKey { .. } => (S::BAD_REQUEST, "reserved_meta_key"),
            Error::InlineTooLarge { .. } | Error::RecordTooLarge { .. } => {
                (S::PAYLOAD_TOO_LARGE, "too_large")
            }

            Error::Stream(_) => (S::BAD_REQUEST, "stream_failed"),

            _ => (S::INTERNAL_SERVER_ERROR, "internal"),
        };

        let message = if matches!(error, Error::IndexBehind { .. }) {
            format!("{error}")
        } else {
            error.to_string()
        };

        ApiError {
            status,
            kind,
            message,
            retry_after_secs: None,
        }
    }
}

pub type ApiResult<T> = std::result::Result<T, ApiError>;
