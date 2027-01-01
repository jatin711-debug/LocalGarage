//! Turning engine failures into honest HTTP.
//!
//! The mapping that matters most is [`lg_core::Error::IndexBehind`]. It means
//! the commit point was passed and the write is durable, but the index did not
//! take it, so the node cannot show it yet; its next write (or a restart)
//! replays it from the journal. Reporting that as a plain failure would tell
//! the client its write was lost when it was not, so the response says
//! exactly what happened:
//!
//! ```text
//! 503 Service Unavailable
//! Retry-After: 1
//! { "kind": "index_behind", "committed": true, "durable_through_lsn": 42, "error": "..." }
//! ```
//!
//! A client re-sends the write with the same idempotency key. The retry
//! catches the index up first and then finds the key, so it returns the
//! original result instead of writing twice. `index_stale` (nothing was
//! committed; the index could not catch up) takes the same retry.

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
    /// Set when the write this error answers is nevertheless durable: the
    /// journal position it is durable through. The body then says
    /// `"committed": true`.
    pub durable_through_lsn: Option<u64>,
}

impl ApiError {
    pub fn new(status: StatusCode, kind: &'static str, message: impl Into<String>) -> Self {
        ApiError {
            status,
            kind,
            message: message.into(),
            retry_after_secs: None,
            durable_through_lsn: None,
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

    /// Everything this needs is in use right now.
    pub fn busy(message: impl Into<String>) -> Self {
        let mut error = ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "busy", message);
        error.retry_after_secs = Some(5);
        error
    }

    pub fn rate_limited(retry_after_secs: u64, message: impl Into<String>) -> Self {
        let mut error = ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", message);
        error.retry_after_secs = Some(retry_after_secs);
        error
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({
            "error": self.message,
            "kind": self.kind,
        });
        if let Some(lsn) = self.durable_through_lsn {
            body["committed"] = json!(true);
            body["durable_through_lsn"] = json!(lsn);
        }
        let body = Json(body);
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
        ApiError::from(&error)
    }
}

impl From<&Error> for ApiError {
    fn from(error: &Error) -> Self {
        use StatusCode as S;

        let (status, kind) = match error {
            // The write landed. Saying otherwise would be a lie about durability.
            Error::IndexBehind { .. } => (S::SERVICE_UNAVAILABLE, "index_behind"),
            Error::IndexStale { .. } | Error::IndexGap { .. } => {
                (S::SERVICE_UNAVAILABLE, "index_stale")
            }
            Error::JournalUnusable { .. } => (S::SERVICE_UNAVAILABLE, "journal_unusable"),
            // Nothing was committed; an immediate retry is expected to work.
            Error::StagedChunkVanished { .. } => (S::SERVICE_UNAVAILABLE, "upload_raced"),
            Error::MaintenanceHeld { .. } => (S::CONFLICT, "maintenance_deferred"),
            Error::JournalSetAside { .. } => (S::CONFLICT, "journal_set_aside"),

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
            Error::SessionChunkTooLarge { .. } | Error::TooManyChunks { .. } => {
                (S::PAYLOAD_TOO_LARGE, "too_large")
            }
            Error::ObjectTooLarge { .. } => (S::PAYLOAD_TOO_LARGE, "too_large"),

            // Nothing was written. The operator has to restart with the key.
            Error::VaultLocked | Error::VaultKeyMismatch | Error::KeyRequired => {
                (S::SERVICE_UNAVAILABLE, "vault_locked")
            }

            Error::ReservedMetaKey { .. } => (S::BAD_REQUEST, "reserved_meta_key"),
            Error::InlineTooLarge { .. } | Error::RecordTooLarge { .. } => {
                (S::PAYLOAD_TOO_LARGE, "too_large")
            }

            Error::Stream(_) => (S::BAD_REQUEST, "stream_failed"),
            Error::InvalidInput(_) => (S::BAD_REQUEST, "invalid_input"),
            Error::NotFound(_) => (S::NOT_FOUND, "not_found"),

            _ => (S::INTERNAL_SERVER_ERROR, "internal"),
        };

        let (retry_after_secs, durable_through_lsn) = match error {
            // The index catches up from the journal on the next write, which
            // the retry itself is.
            Error::IndexBehind { lsn, .. } => (Some(1), Some(*lsn)),
            Error::IndexStale { .. } | Error::IndexGap { .. } => (Some(1), None),
            _ => (None, None),
        };

        ApiError {
            status,
            kind,
            message: error.to_string(),
            retry_after_secs,
            durable_through_lsn,
        }
    }
}

pub type ApiResult<T> = std::result::Result<T, ApiError>;

#[cfg(test)]
mod tests {
    use super::*;

    async fn body(response: Response) -> (StatusCode, Option<String>, serde_json::Value) {
        use http_body_util::BodyExt;
        let status = response.status();
        let retry = response
            .headers()
            .get("retry-after")
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, retry, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn a_durable_write_the_index_missed_is_reported_as_committed() {
        let behind = Error::IndexBehind {
            lsn: 42,
            source: Box::new(Error::Encode("injected".into())),
        };
        let (status, retry, json) = body(ApiError::from(behind).into_response()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(retry.as_deref(), Some("1"));
        assert_eq!(json["kind"], "index_behind");
        assert_eq!(json["committed"], true);
        assert_eq!(json["durable_through_lsn"], 42);

        let stale = Error::IndexStale {
            index_next: 3,
            journal_next: 5,
        };
        let (status, retry, json) = body(ApiError::from(stale).into_response()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(retry.as_deref(), Some("1"));
        assert_eq!(json["kind"], "index_stale");
        assert!(json.get("committed").is_none());

        let (_, retry, json) = body(ApiError::not_found("gone").into_response()).await;
        assert_eq!(retry, None);
        assert!(json.get("committed").is_none());
    }
}
