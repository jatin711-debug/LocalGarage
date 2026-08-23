//! LocalGarage Rust Client SDK.
//!
//! Provides an ergonomic asynchronous client to interact with LocalGarage nodes.

pub mod error;
pub mod types;
pub mod vfs;
pub mod webdav;

pub use error::{Error, Result};
pub use types::{
    HealthResponse, LibraryQuery, ListResponse, ObjectMeta, SessionStatus, StageChunkMeta,
    TrashObject, TrashResponse,
};
pub use vfs::{VfsNode, VirtualFileSystem};
pub use webdav::{serve_webdav, WebDavState};

/// Maximum plaintext payload accepted for one resumable session chunk. The
/// daemon encrypts each session chunk independently, so splitting must happen
/// before the request rather than after ciphertext is produced.
pub const SESSION_CHUNK_MAX: usize = 4 * 1024 * 1024;

use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, RANGE};
use reqwest::{Client as HttpClient, StatusCode};
use serde_json::json;
use std::sync::Arc;

/// Client for communicating with a LocalGarage daemon endpoint.
#[derive(Clone, Debug)]
pub struct Client {
    endpoint: String,
    token: Option<String>,
    http: HttpClient,
}

impl Client {
    /// Create a client without authentication (for open local daemons).
    pub fn new(endpoint: impl Into<String>) -> Result<Self> {
        let endpoint = endpoint.into().trim_end_matches('/').to_string();
        Ok(Client {
            endpoint,
            token: None,
            http: HttpClient::builder().build()?,
        })
    }

    /// Create a client with a bearer token.
    pub fn with_token(endpoint: impl Into<String>, token: impl Into<String>) -> Result<Self> {
        let endpoint = endpoint.into().trim_end_matches('/').to_string();
        Ok(Client {
            endpoint,
            token: Some(token.into()),
            http: HttpClient::builder().build()?,
        })
    }

    /// Create a client with a caller-owned HTTP transport.
    ///
    /// This is useful for long-lived applications such as the TUI, which need
    /// one configured connection pool with explicit timeouts and TLS policy
    /// instead of constructing a fresh transport for every refresh.
    pub fn with_http_client(
        endpoint: impl Into<String>,
        token: Option<String>,
        http: HttpClient,
    ) -> Result<Self> {
        let endpoint = endpoint.into().trim_end_matches('/').to_string();
        Ok(Client {
            endpoint,
            token,
            http,
        })
    }

    /// Create a client for an HTTPS endpoint with a trusted root certificate in PEM format.
    pub fn with_root_certificate(
        endpoint: impl Into<String>,
        token: Option<String>,
        cert_pem: &[u8],
    ) -> Result<Self> {
        let endpoint = endpoint.into().trim_end_matches('/').to_string();
        let cert = reqwest::Certificate::from_pem(cert_pem)?;
        let http = HttpClient::builder().add_root_certificate(cert).build()?;
        Ok(Client {
            endpoint,
            token,
            http,
        })
    }

    /// Create a client that accepts invalid TLS certificates.
    ///
    /// This disables server identity verification and is intended only for
    /// explicit local development. Prefer a trusted root or an `lg://` URI with
    /// a SHA-256 certificate fingerprint.
    pub fn danger_insecure_tls(endpoint: impl Into<String>, token: Option<String>) -> Result<Self> {
        let endpoint = endpoint.into().trim_end_matches('/').to_string();
        let http = HttpClient::builder()
            .danger_accept_invalid_certs(true)
            .build()?;
        Ok(Client {
            endpoint,
            token,
            http,
        })
    }

    /// Create an HTTPS client that accepts only the certificate with the given
    /// SHA-256 fingerprint.
    ///
    /// A fingerprint is an explicit server-identity trust decision. The TLS
    /// handshake signatures are still verified, while CA and hostname checks
    /// are replaced by exact leaf-certificate pinning.
    pub fn with_pinned_certificate(
        endpoint: impl Into<String>,
        token: Option<String>,
        fingerprint: &str,
    ) -> Result<Self> {
        let endpoint = endpoint.into().trim_end_matches('/').to_string();
        if !endpoint.starts_with("https://") {
            return Err(Error::Configuration(
                "certificate pinning requires an HTTPS endpoint".to_string(),
            ));
        }

        let expected = parse_fingerprint(fingerprint)?;
        let provider = rustls::crypto::ring::default_provider();
        let verifier = FingerprintVerifier {
            expected,
            algorithms: provider.signature_verification_algorithms,
        };
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|error| Error::Configuration(error.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        let http = HttpClient::builder().use_preconfigured_tls(tls).build()?;
        Ok(Client {
            endpoint,
            token,
            http,
        })
    }

    /// Parse a connection URI while preserving secure TLS defaults.
    ///
    /// Standard HTTPS endpoints use platform/WebPKI certificate validation.
    /// An `lg://` URI carrying `fp=` pins that exact leaf certificate. TLS
    /// validation is disabled only when `insecure` is explicitly true.
    pub fn from_uri(uri: &str, override_token: Option<String>, insecure: bool) -> Result<Self> {
        let parsed = parse_connection_uri(uri)?;
        let final_token = override_token.or(parsed.token);

        if parsed.endpoint.starts_with("https://") {
            if insecure {
                Self::danger_insecure_tls(parsed.endpoint, final_token)
            } else if let Some(fingerprint) = parsed.fingerprint {
                Self::with_pinned_certificate(parsed.endpoint, final_token, &fingerprint)
            } else if let Some(token) = final_token {
                Self::with_token(parsed.endpoint, token)
            } else {
                Self::new(parsed.endpoint)
            }
        } else if let Some(token) = final_token {
            Self::with_token(parsed.endpoint, token)
        } else {
            Self::new(parsed.endpoint)
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.endpoint)
    }

    fn auth_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(token) = &self.token {
            if let Ok(val) = HeaderValue::from_str(&format!("Bearer {token}")) {
                headers.insert(AUTHORIZATION, val);
            }
        }
        headers
    }

    /// Put an object, streaming raw binary data.
    pub async fn put(&self, name: &str, data: impl Into<Bytes>) -> Result<ObjectMeta> {
        self.put_with_idempotency(name, data, None).await
    }

    /// Put an object with an optional idempotency key.
    pub async fn put_with_idempotency(
        &self,
        name: &str,
        data: impl Into<Bytes>,
        idempotency_key: Option<&str>,
    ) -> Result<ObjectMeta> {
        let mut req = self
            .http
            .put(self.url(&format!("/v1/objects/{name}")))
            .headers(self.auth_headers())
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(data.into());

        if let Some(key) = idempotency_key {
            req = req.header("x-lg-idempotency-key", key);
        }

        let res = req.send().await?;
        handle_error(res.status(), name, res).await
    }

    /// Stream an object's payload directly to the daemon without buffering whole files in memory.
    pub async fn put_stream<S>(
        &self,
        name: &str,
        stream: S,
        idempotency_key: Option<&str>,
    ) -> Result<ObjectMeta>
    where
        S: futures_util::Stream<Item = std::result::Result<Bytes, std::io::Error>>
            + Send
            + Sync
            + 'static,
    {
        let mut req = self
            .http
            .put(self.url(&format!("/v1/objects/{name}")))
            .headers(self.auth_headers())
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(reqwest::Body::wrap_stream(stream));

        if let Some(key) = idempotency_key {
            req = req.header("x-lg-idempotency-key", key);
        }

        let res = req.send().await?;
        handle_error(res.status(), name, res).await
    }

    /// Download an object as a non-blocking byte stream.
    pub async fn get_stream(
        &self,
        name: &str,
    ) -> Result<(
        u64,
        impl futures_util::Stream<Item = std::result::Result<Bytes, reqwest::Error>>,
    )> {
        let res = self
            .http
            .get(self.url(&format!("/v1/objects/{name}")))
            .headers(self.auth_headers())
            .send()
            .await?;

        if res.status() == StatusCode::NOT_FOUND {
            return Err(Error::NotFound {
                name: name.to_string(),
            });
        }
        if res.status() == StatusCode::UNAUTHORIZED {
            return Err(Error::Unauthorized {
                message: "unauthorized".to_string(),
            });
        }
        if !res.status().is_success() {
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            return Err(Error::Api {
                status,
                kind: "error".to_string(),
                message: text,
            });
        }

        let expected_len = res
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);

        Ok((expected_len, res.bytes_stream()))
    }

    /// Stream a specific byte range of an object.
    pub async fn get_range_stream(
        &self,
        name: &str,
        start: u64,
        end: u64,
    ) -> Result<(
        u64,
        impl futures_util::Stream<Item = std::result::Result<Bytes, reqwest::Error>>,
    )> {
        let range_header = format!("bytes={start}-{end}");
        let res = self
            .http
            .get(self.url(&format!("/v1/objects/{name}")))
            .headers(self.auth_headers())
            .header(RANGE, range_header)
            .send()
            .await?;

        if res.status() == StatusCode::NOT_FOUND {
            return Err(Error::NotFound {
                name: name.to_string(),
            });
        }
        if res.status() == StatusCode::UNAUTHORIZED {
            return Err(Error::Unauthorized {
                message: "unauthorized".to_string(),
            });
        }
        if !res.status().is_success() {
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            return Err(Error::Api {
                status,
                kind: "error".to_string(),
                message: text,
            });
        }

        let content_len = res
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);

        Ok((content_len, res.bytes_stream()))
    }

    /// Download the content of an object.
    ///
    /// Verifies that Content-Length is satisfied. On a damaged chunk, the daemon
    /// cuts the transfer short and this method returns [`Error::TruncatedDownload`].
    pub async fn get(&self, name: &str) -> Result<Vec<u8>> {
        let res = self
            .http
            .get(self.url(&format!("/v1/objects/{name}")))
            .headers(self.auth_headers())
            .send()
            .await?;

        if res.status() == StatusCode::NOT_FOUND {
            return Err(Error::NotFound {
                name: name.to_string(),
            });
        }
        if res.status() == StatusCode::UNAUTHORIZED {
            return Err(Error::Unauthorized {
                message: "unauthorized".to_string(),
            });
        }
        if !res.status().is_success() {
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            return Err(Error::Api {
                status,
                kind: "error".to_string(),
                message: text,
            });
        }

        let expected_len = res
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());

        let bytes = res.bytes().await?;
        if let Some(expected) = expected_len {
            if bytes.len() as u64 != expected {
                return Err(Error::TruncatedDownload {
                    expected,
                    actual: bytes.len() as u64,
                });
            }
        }

        Ok(bytes.to_vec())
    }

    /// Download a byte subrange of an object using HTTP Range header.
    pub async fn get_range(&self, name: &str, start: u64, end: Option<u64>) -> Result<Vec<u8>> {
        let range_val = match end {
            Some(e) => format!("bytes={start}-{e}"),
            None => format!("bytes={start}-"),
        };

        let res = self
            .http
            .get(self.url(&format!("/v1/objects/{name}")))
            .headers(self.auth_headers())
            .header("range", range_val)
            .send()
            .await?;

        if res.status() == StatusCode::NOT_FOUND {
            return Err(Error::NotFound {
                name: name.to_string(),
            });
        }
        if res.status() == StatusCode::UNAUTHORIZED {
            return Err(Error::Unauthorized {
                message: "unauthorized".to_string(),
            });
        }
        if res.status() == StatusCode::RANGE_NOT_SATISFIABLE {
            return Err(Error::Api {
                status: res.status(),
                kind: "range_not_satisfiable".to_string(),
                message: "requested byte range not satisfiable".to_string(),
            });
        }
        if !res.status().is_success() {
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            return Err(Error::Api {
                status,
                kind: "error".to_string(),
                message: text,
            });
        }

        let expected_len = res
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());

        let bytes = res.bytes().await?;
        if let Some(expected) = expected_len {
            if bytes.len() as u64 != expected {
                return Err(Error::TruncatedDownload {
                    expected,
                    actual: bytes.len() as u64,
                });
            }
        }

        Ok(bytes.to_vec())
    }

    /// Retrieve object metadata via HEAD without downloading bytes.
    pub async fn head(&self, name: &str) -> Result<Option<ObjectMeta>> {
        let res = self
            .http
            .head(self.url(&format!("/v1/objects/{name}")))
            .headers(self.auth_headers())
            .send()
            .await?;

        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if res.status() == StatusCode::UNAUTHORIZED {
            return Err(Error::Unauthorized {
                message: "unauthorized".to_string(),
            });
        }
        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: "head request failed".to_string(),
            });
        }

        let headers = res.headers();
        let size = headers
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let content_hash = headers
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim_matches('"').to_string())
            .unwrap_or_default();
        let version = headers
            .get("x-lg-version")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let object_id = headers
            .get("x-lg-object-id")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let lsn = headers
            .get("x-lg-lsn")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mime_type = headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();

        Ok(Some(ObjectMeta {
            name: name.to_string(),
            object_id,
            version,
            size,
            content_hash,
            mime_type,
            lsn,
            deduplicated: false,
        }))
    }

    /// Delete an object (idempotent tombstone). Returns true if deleted.
    pub async fn delete(&self, name: &str) -> Result<bool> {
        let res = self
            .http
            .delete(self.url(&format!("/v1/objects/{name}")))
            .headers(self.auth_headers())
            .send()
            .await?;

        if res.status() == StatusCode::NO_CONTENT {
            Ok(true)
        } else if res.status() == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            Err(Error::Api {
                status,
                kind: "error".to_string(),
                message: text,
            })
        }
    }

    /// List objects in the authenticated owner's recoverable trash.
    pub async fn list_trash(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: Option<usize>,
    ) -> Result<TrashResponse> {
        let mut req = self
            .http
            .get(self.url("/v1/trash"))
            .headers(self.auth_headers())
            .query(&[("prefix", prefix)]);
        if let Some(after) = after {
            req = req.query(&[("after", after)]);
        }
        if let Some(limit) = limit {
            req = req.query(&[("limit", limit.to_string())]);
        }
        let res = req.send().await?;
        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }
        Ok(res.json().await?)
    }

    /// Restore a deleted object name. Returns false when there is no trash
    /// entry by that name.
    pub async fn restore(&self, name: &str) -> Result<bool> {
        let res = self
            .http
            .post(self.url("/v1/trash/restore"))
            .headers(self.auth_headers())
            .json(&json!({ "name": name }))
            .send()
            .await?;
        if res.status() == StatusCode::NO_CONTENT {
            Ok(true)
        } else if res.status() == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            })
        }
    }

    /// Restore every recoverable object in the authenticated owner's trash.
    pub async fn restore_all(&self) -> Result<bool> {
        let res = self
            .http
            .post(self.url("/v1/trash/restore-all"))
            .headers(self.auth_headers())
            .send()
            .await?;
        if res.status() == StatusCode::NO_CONTENT {
            Ok(true)
        } else if res.status() == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            })
        }
    }

    /// Permanently purge one deleted object name.
    pub async fn purge_trash(&self, name: &str) -> Result<bool> {
        let res = self
            .http
            .post(self.url("/v1/trash/purge"))
            .headers(self.auth_headers())
            .json(&json!({ "name": name }))
            .send()
            .await?;
        if res.status() == StatusCode::NO_CONTENT {
            Ok(true)
        } else if res.status() == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            })
        }
    }

    /// Permanently purge every deleted object in the authenticated owner's
    /// trash. Physical chunks remain subject to safe background GC.
    pub async fn purge_all_trash(&self) -> Result<bool> {
        let res = self
            .http
            .delete(self.url("/v1/trash"))
            .headers(self.auth_headers())
            .send()
            .await?;
        if res.status() == StatusCode::NO_CONTENT {
            Ok(true)
        } else if res.status() == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            })
        }
    }

    /// List objects under a prefix with optional pagination.
    pub async fn list(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: Option<usize>,
    ) -> Result<ListResponse> {
        let mut req = self
            .http
            .get(self.url("/v1/objects"))
            .headers(self.auth_headers())
            .query(&[("prefix", prefix)]);

        if let Some(after) = after {
            req = req.query(&[("after", after)]);
        }
        if let Some(limit) = limit {
            req = req.query(&[("limit", limit.to_string())]);
        }

        let res = req.send().await?;
        if !res.status().is_success() {
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            return Err(Error::Api {
                status,
                kind: "error".to_string(),
                message: text,
            });
        }

        Ok(res.json().await?)
    }

    /// Query the authenticated user's library using server-side media and
    /// metadata filters. Pagination remains cursor-based so large libraries do
    /// not require the client to download every object name.
    pub async fn list_filtered(&self, query: &LibraryQuery) -> Result<ListResponse> {
        let mut req = self
            .http
            .get(self.url("/v1/objects"))
            .headers(self.auth_headers());
        if let Some(value) = &query.prefix {
            req = req.query(&[("prefix", value)]);
        }
        if let Some(value) = &query.after {
            req = req.query(&[("after", value)]);
        }
        if let Some(value) = query.limit {
            req = req.query(&[("limit", value.to_string())]);
        }
        if let Some(value) = &query.kind {
            req = req.query(&[("kind", value)]);
        }
        if let Some(value) = &query.mime {
            req = req.query(&[("mime", value)]);
        }
        if let Some(value) = &query.search {
            req = req.query(&[("q", value)]);
        }
        if let Some(value) = query.from_unix_ms {
            req = req.query(&[("from_unix_ms", value.to_string())]);
        }
        if let Some(value) = query.to_unix_ms {
            req = req.query(&[("to_unix_ms", value.to_string())]);
        }
        if let Some(value) = query.min_size {
            req = req.query(&[("min_size", value.to_string())]);
        }
        if let Some(value) = query.max_size {
            req = req.query(&[("max_size", value.to_string())]);
        }
        let res = req.send().await?;
        if !res.status().is_success() {
            let status = res.status();
            return Err(Error::Api {
                status,
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }
        Ok(res.json().await?)
    }

    /// Inspect daemon health.
    pub async fn health(&self) -> Result<HealthResponse> {
        let res = self.http.get(self.url("/v1/health")).send().await?;
        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }
        Ok(res.json().await?)
    }

    /// Fetch Prometheus exposition metrics.
    pub async fn metrics(&self) -> Result<String> {
        let res = self.http.get(self.url("/v1/metrics")).send().await?;
        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }
        Ok(res.text().await?)
    }

    /// Start an administrator-authorized asynchronous backup job.
    pub async fn start_backup(&self, name: &str) -> Result<serde_json::Value> {
        let res = self
            .http
            .post(self.url("/v1/system/backups"))
            .headers(self.auth_headers())
            .json(&json!({ "name": name }))
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "backup_failed".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }
        Ok(res.json().await?)
    }

    /// Read an administrator backup job status.
    pub async fn backup_status(&self, job_id: &str) -> Result<serde_json::Value> {
        let res = self
            .http
            .get(self.url(&format!("/v1/system/backups/{job_id}")))
            .headers(self.auth_headers())
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "backup_status_failed".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }
        Ok(res.json().await?)
    }

    /// Fetch sanitized administrator diagnostics.
    pub async fn diagnostics(&self) -> Result<serde_json::Value> {
        let res = self
            .http
            .get(self.url("/v1/system/diagnostics"))
            .headers(self.auth_headers())
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "diagnostics_failed".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }
        Ok(res.json().await?)
    }

    /// Read a bounded keyset page of redacted administrator audit events.
    pub async fn audit(&self, after: Option<u64>, limit: usize) -> Result<serde_json::Value> {
        let mut req = self
            .http
            .get(self.url("/v1/admin/audit"))
            .headers(self.auth_headers())
            .query(&[("limit", limit.clamp(1, 200).to_string())]);
        if let Some(after) = after {
            req = req.query(&[("after", after.to_string())]);
        }
        let res = req.send().await?;
        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "audit_failed".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }
        Ok(res.json().await?)
    }

    // ---- multipart session APIs ----

    /// Start a new multipart upload session.
    pub async fn create_upload_session(&self, name: &str) -> Result<String> {
        let res = self
            .http
            .post(self.url("/v1/uploads/sessions"))
            .headers(self.auth_headers())
            .json(&json!({ "name": name }))
            .send()
            .await?;

        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }

        let body: serde_json::Value = res.json().await?;
        let session_id = body["session_id"]
            .as_str()
            .ok_or_else(|| Error::Api {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                kind: "invalid_response".to_string(),
                message: "missing session_id in response".to_string(),
            })?
            .to_string();
        Ok(session_id)
    }

    /// Upload one chunk of a multipart upload session.
    pub async fn stage_chunk(
        &self,
        session_id: &str,
        seq: u32,
        data: impl Into<Bytes>,
    ) -> Result<StageChunkMeta> {
        let data = data.into();
        if data.len() > SESSION_CHUNK_MAX {
            return Err(Error::Api {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                kind: "session_chunk_too_large".to_string(),
                message: format!("session chunks are limited to {SESSION_CHUNK_MAX} bytes"),
            });
        }
        let res = self
            .http
            .put(self.url(&format!("/v1/uploads/sessions/{session_id}/chunks/{seq}")))
            .headers(self.auth_headers())
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(data)
            .send()
            .await?;

        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }

        Ok(res.json().await?)
    }

    /// Split a large plaintext buffer into bounded session chunks and stage
    /// them with contiguous sequence numbers. This keeps encrypted and
    /// unencrypted resumable uploads on the same fixed-chunk contract.
    pub async fn stage_chunks(
        &self,
        session_id: &str,
        first_seq: u32,
        data: impl Into<Bytes>,
    ) -> Result<Vec<StageChunkMeta>> {
        let data = data.into();
        if data.is_empty() {
            return Ok(vec![self.stage_chunk(session_id, first_seq, data).await?]);
        }
        let mut results = Vec::new();
        for (index, part) in data.chunks(SESSION_CHUNK_MAX).enumerate() {
            results.push(
                self.stage_chunk(
                    session_id,
                    first_seq + index as u32,
                    Bytes::copy_from_slice(part),
                )
                .await?,
            );
        }
        Ok(results)
    }

    /// Get current status of a multipart upload session.
    pub async fn get_session(&self, session_id: &str) -> Result<SessionStatus> {
        let res = self
            .http
            .get(self.url(&format!("/v1/uploads/sessions/{session_id}")))
            .headers(self.auth_headers())
            .send()
            .await?;

        if res.status() == StatusCode::NOT_FOUND {
            return Err(Error::NotFound {
                name: session_id.to_string(),
            });
        }
        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }

        Ok(res.json().await?)
    }

    /// Commit a completed multipart upload session into an object version.
    pub async fn commit_upload_session(&self, session_id: &str) -> Result<ObjectMeta> {
        let res = self
            .http
            .post(self.url(&format!("/v1/uploads/sessions/{session_id}/commit")))
            .headers(self.auth_headers())
            .send()
            .await?;

        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }

        Ok(res.json().await?)
    }

    /// Abort a multipart upload session. Returns true if aborted.
    pub async fn abort_upload_session(&self, session_id: &str) -> Result<bool> {
        let res = self
            .http
            .delete(self.url(&format!("/v1/uploads/sessions/{session_id}")))
            .headers(self.auth_headers())
            .send()
            .await?;

        if res.status() == StatusCode::NO_CONTENT {
            Ok(true)
        } else if res.status() == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            })
        }
    }

    /// Mint an ephemeral Magic Drop token for web/mobile uploads.
    pub async fn create_drop_token(
        &self,
        label: &str,
        prefix: &str,
        expires_in_secs: u64,
        max_bytes: Option<u64>,
    ) -> Result<DropTokenInfo> {
        let body = serde_json::json!({
            "label": label,
            "prefix": prefix,
            "expires_in_secs": expires_in_secs,
            "max_bytes": max_bytes,
        });

        let res = self
            .http
            .post(self.url("/v1/drop-tokens"))
            .headers(self.auth_headers())
            .json(&body)
            .send()
            .await?;

        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }

        Ok(res.json().await?)
    }

    /// List all active Magic Drop tokens.
    pub async fn list_drop_tokens(&self) -> Result<Vec<DropTokenInfo>> {
        let res = self
            .http
            .get(self.url("/v1/drop-tokens"))
            .headers(self.auth_headers())
            .send()
            .await?;

        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: res.text().await.unwrap_or_default(),
            });
        }

        Ok(res.json().await?)
    }
}

/// Metadata describing an ephemeral Magic Drop capability token.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DropTokenInfo {
    pub id: String,
    pub label: String,
    pub prefix: String,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
    pub max_bytes: Option<u64>,
    pub bytes_uploaded: u64,
}

async fn handle_error(
    status: StatusCode,
    name: &str,
    res: reqwest::Response,
) -> Result<ObjectMeta> {
    if status.is_success() {
        return Ok(res.json().await?);
    }
    if status == StatusCode::NOT_FOUND {
        return Err(Error::NotFound {
            name: name.to_string(),
        });
    }
    if status == StatusCode::UNAUTHORIZED {
        return Err(Error::Unauthorized {
            message: "unauthorized".to_string(),
        });
    }
    let text = res.text().await.unwrap_or_default();
    Err(Error::Api {
        status,
        kind: "error".to_string(),
        message: text,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionUri {
    pub endpoint: String,
    pub token: Option<String>,
    pub is_tls: bool,
    pub fingerprint: Option<String>,
}

#[derive(Debug)]
struct FingerprintVerifier {
    expected: [u8; 32],
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl rustls::client::danger::ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls_pki_types::CertificateDer<'_>,
        _intermediates: &[rustls_pki_types::CertificateDer<'_>],
        _server_name: &rustls_pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls_pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let actual = ring::digest::digest(&ring::digest::SHA256, end_entity.as_ref());
        if actual.as_ref() != self.expected {
            return Err(rustls::Error::General(
                "certificate fingerprint does not match the connection URI".to_string(),
            ));
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls_pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls_pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn parse_fingerprint(value: &str) -> Result<[u8; 32]> {
    let clean = value
        .strip_prefix("SHA256:")
        .unwrap_or(value)
        .replace([':', ' '], "")
        .to_ascii_lowercase();
    if clean.len() != 64 {
        return Err(Error::Configuration(
            "certificate fingerprint must contain 32 SHA-256 bytes".to_string(),
        ));
    }
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&clean[index * 2..index * 2 + 2], 16).map_err(|_| {
            Error::Configuration(
                "certificate fingerprint must contain only hexadecimal bytes".to_string(),
            )
        })?;
    }
    Ok(out)
}

/// Parse a standard or LocalGarage connection URI, retaining any TLS pin.
pub fn parse_connection_uri(uri: &str) -> Result<ConnectionUri> {
    let trimmed = uri.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Ok(ConnectionUri {
            endpoint: trimmed.trim_end_matches('/').to_string(),
            token: None,
            is_tls: trimmed.starts_with("https://"),
            fingerprint: None,
        });
    }

    if let Some(rest) = trimmed.strip_prefix("lg://") {
        let (main_part, query_part) = match rest.split_once('?') {
            Some((main, query)) => (main, Some(query)),
            None => (rest, None),
        };
        let host_port = match main_part.split_once('@') {
            Some((_node_id, value)) => value,
            None => main_part,
        };
        if host_port.is_empty() {
            return Err(Error::Configuration(
                "connection URI must contain a host".to_string(),
            ));
        }

        let mut token = None;
        let mut is_tls = false;
        let mut fingerprint = None;
        if let Some(query) = query_part {
            for pair in query.split('&') {
                if let Some((key, value)) = pair.split_once('=') {
                    match key {
                        "token" => token = Some(value.to_string()),
                        "fp" => {
                            parse_fingerprint(value)?;
                            fingerprint = Some(value.to_string());
                            is_tls = true;
                        }
                        "tls" => is_tls = true,
                        _ => {}
                    }
                }
            }
        }

        return Ok(ConnectionUri {
            endpoint: format!("{}://{host_port}", if is_tls { "https" } else { "http" }),
            token,
            is_tls,
            fingerprint,
        });
    }

    Ok(ConnectionUri {
        endpoint: format!("http://{}", trimmed.trim_end_matches('/')),
        token: None,
        is_tls: false,
        fingerprint: None,
    })
}

/// Parse an endpoint URI into `(base_url, token, is_tls)`.
///
/// This compatibility helper validates a supplied fingerprint. New code that
/// needs to enforce the pin should use [`parse_connection_uri`].
pub fn parse_lg_uri(uri: &str) -> Result<(String, Option<String>, bool)> {
    let parsed = parse_connection_uri(uri)?;
    Ok((parsed.endpoint, parsed.token, parsed.is_tls))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_standard_http_and_https_uris() {
        let (url, tok, tls) = parse_lg_uri("http://127.0.0.1:7700/").unwrap();
        assert_eq!(url, "http://127.0.0.1:7700");
        assert_eq!(tok, None);
        assert!(!tls);

        let (url, tok, tls) = parse_lg_uri("https://storage.local:7700").unwrap();
        assert_eq!(url, "https://storage.local:7700");
        assert_eq!(tok, None);
        assert!(tls);
    }

    #[test]
    fn test_parse_magic_lg_uris() {
        let fingerprint = "ab".repeat(32);
        let uri =
            format!("lg://018f3a5b@198.51.100.24:7700?token=mysecret&fp=SHA256:{fingerprint}");
        let parsed = parse_connection_uri(&uri).unwrap();
        assert_eq!(parsed.endpoint, "https://198.51.100.24:7700");
        assert_eq!(parsed.token, Some("mysecret".to_string()));
        assert!(parsed.is_tls);
        assert_eq!(parsed.fingerprint, Some(format!("SHA256:{fingerprint}")));

        let (url, tok, tls) = parse_lg_uri("lg://192.168.1.50:7700").unwrap();
        assert_eq!(url, "http://192.168.1.50:7700");
        assert_eq!(tok, None);
        assert!(!tls);

        assert!(parse_connection_uri("lg://host:7700?fp=not-a-fingerprint").is_err());
    }
}
