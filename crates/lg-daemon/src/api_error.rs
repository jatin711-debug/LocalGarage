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

use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use lg_core::Error;
use serde_json::json;
use std::io::ErrorKind;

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

    pub fn too_large(message: impl Into<String>) -> Self {
        ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", message)
    }

    /// There is room on the node, but not for this account or Drop link.
    pub fn quota_exceeded(message: impl Into<String>) -> Self {
        ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "quota_exceeded", message)
    }

    /// Nothing more can be stored until the daemon opens the vault again.
    pub fn journal_unusable(error: &Error) -> Self {
        tracing::error!(%error, "the journal cannot be written; restart the daemon");
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "journal_unusable",
            "this node could not write to its disk and accepts no more changes; \
             make sure the disk has room, then restart it",
        )
    }

    /// An upload that failed. Its size is limited by the smaller of `maximum`,
    /// which holds for every object, and what is left of a quota.
    pub fn of_upload(error: Error, maximum: u64) -> Self {
        match error {
            Error::ObjectTooLarge { max, .. } if max < maximum => ApiError::quota_exceeded(
                "this does not fit in what is left of the account's storage limit",
            ),
            error => error.into(),
        }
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

/// Give an error that did not come from a handler, such as a path that does not
/// exist or a body that is not the expected JSON, the same form as all others.
pub(crate) async fn in_json(response: Response) -> Response {
    let (status, kind) = match response.status() {
        status if !status.is_client_error() && !status.is_server_error() => return response,
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
            (StatusCode::BAD_REQUEST, "bad_request")
        }
        status @ StatusCode::NOT_FOUND => (status, "not_found"),
        status @ StatusCode::METHOD_NOT_ALLOWED => (status, "method_not_allowed"),
        status @ StatusCode::PAYLOAD_TOO_LARGE => (status, "too_large"),
        status @ StatusCode::UNSUPPORTED_MEDIA_TYPE => (status, "unsupported_media_type"),
        status @ StatusCode::RANGE_NOT_SATISFIABLE => (status, "range_not_satisfiable"),
        status if status.is_client_error() => (status, "bad_request"),
        status => (status, "internal"),
    };
    let is_json = |value: &axum::http::HeaderValue| value.as_bytes() == b"application/json";
    if response.headers().get(CONTENT_TYPE).is_some_and(is_json) {
        return response;
    }
    let (parts, body) = response.into_parts();
    let text = axum::body::to_bytes(body, 64 * 1024)
        .await
        .unwrap_or_default();
    let message = match String::from_utf8_lossy(&text).trim() {
        "" => status
            .canonical_reason()
            .unwrap_or_default()
            .to_ascii_lowercase(),
        text => text.to_string(),
    };
    // `Allow`, `Content-Range` and the like stay.
    let mut response = ApiError::new(status, kind, message).into_response();
    for (name, value) in &parts.headers {
        if name != CONTENT_TYPE && name != CONTENT_LENGTH {
            response.headers_mut().append(name, value.clone());
        }
    }
    response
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
            Error::JournalUnusable { .. } => return ApiError::journal_unusable(error),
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
            Error::Io { source, .. } if source.kind() == ErrorKind::StorageFull => {
                tracing::error!(%error, "the disk is full");
                return ApiError::new(
                    S::INSUFFICIENT_STORAGE,
                    "out_of_space",
                    "the disk of this node is full",
                );
            }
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

        // What is wrong inside the node is for whoever runs it. The details name
        // files on its disk.
        let message = match kind {
            "data_corrupt" | "data_missing" | "manifest_mismatch" => {
                tracing::error!(%error, "a stored object is damaged");
                "the object is damaged on the disk of this node; upload it again if you have a copy"
                    .to_string()
            }
            "internal" | "index_corrupt" | "journal_damaged" => {
                tracing::error!(%error, kind, "a request failed");
                "something is wrong on this node; its log says what".to_string()
            }
            _ => error.to_string(),
        };

        ApiError {
            status,
            kind,
            message,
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
